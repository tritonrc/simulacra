#![cfg(any(feature = "openai", feature = "gemini"))]

#[path = "native_tool_names/fixture.rs"]
mod fixture;
#[cfg(any(feature = "openai", feature = "anthropic"))]
#[path = "native_tool_names/legacy.rs"]
mod legacy;
#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
#[path = "native_tool_names/rejection_telemetry.rs"]
mod rejection_telemetry;
#[path = "native_tool_names/rejections.rs"]
mod rejections;
mod support;

use std::{collections::HashSet, sync::Mutex};

use fixture::{Delivery, Native, exchange, fixture};
use serde_json::{Value, json};
use simulacra_provider::{ProviderFailure, provider_failure};
use simulacra_types::{
    Message, ProviderError, ProviderResponse, ProviderStreamEvent, ProviderStreamSink, Role,
    TokenUsage, ToolCallMessage, ToolDefinition,
};
use support::{fresh_budget, user_message};

const QUALIFIED: &str = "connector.team.lookup";
const REMOVED: &str = "removed.connector.lookup";
const ARGUMENT: &str = "private-fixture-query";

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: format!("Dispatch {name}"),
        input_schema: json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
    }
}

fn definition<'a>(body: &'a Value, name: &str) -> &'a Value {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["description"] == format!("Dispatch {name}"))
        .unwrap()
}

fn wire_name<'a>(body: &'a Value, name: &str) -> &'a str {
    definition(body, name)["name"].as_str().unwrap()
}

fn portable(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn call_id(index: usize, streamed: bool) -> String {
    format!("call-{}", index + if streamed { 2 } else { 1 })
}

fn call_arguments(index: usize) -> Value {
    json!({"q":format!("{ARGUMENT}-{index}")})
}

fn check_calls(message: &Message, names: &[&str], streamed: bool) {
    assert_eq!(message.tool_calls.len(), names.len());
    for (index, (call, &name)) in message.tool_calls.iter().zip(names).enumerate() {
        assert_eq!(call.name, name);
        assert_eq!(call.id, call_id(index, streamed));
        assert_eq!(call.arguments, call_arguments(index));
    }
}

fn history_call<'a>(native: Native, body: &'a Value, id: &str) -> &'a Value {
    let id_field = match native {
        Native::Responses => "call_id",
        Native::Interactions => "id",
    };
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call" && item[id_field] == id)
        .unwrap()
}

#[derive(Default)]
struct Events(Mutex<Vec<ProviderStreamEvent>>);

impl ProviderStreamSink for Events {
    fn emit(&self, event: ProviderStreamEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Events {
    fn assert_empty(self) {
        assert!(
            self.0.into_inner().unwrap().is_empty(),
            "an unoffered call emitted a stream event"
        );
    }

    fn check_calls(self, names: &[&str]) {
        let mut observed = vec![(false, false, String::new()); names.len()];
        for event in self.0.into_inner().unwrap() {
            if let ProviderStreamEvent::ToolCallDelta {
                index,
                name,
                tool_call_id,
                arguments_delta,
            } = event
            {
                let index = usize::try_from(index).unwrap();
                let (has_name, has_id, args) = &mut observed[index];
                if let Some(name) = name {
                    assert_eq!(name, names[index]);
                    *has_name = true;
                }
                if let Some(id) = tool_call_id {
                    assert_eq!(id, call_id(index, true));
                    *has_id = true;
                }
                args.push_str(&arguments_delta);
            }
        }
        for (index, (has_name, has_id, args)) in observed.into_iter().enumerate() {
            assert!(has_name && has_id, "missing call identity at index {index}");
            assert_eq!(
                serde_json::from_str::<Value>(&args).unwrap(),
                call_arguments(index)
            );
        }
    }
}

#[track_caller]
fn assert_native_usage(usage: &TokenUsage, case: &str) {
    assert_eq!(
        [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_input_tokens,
            usage.cache_write_input_tokens,
        ],
        [5, 3, 2, 0],
        "{case}: normalized reply usage"
    );
}

#[track_caller]
fn assert_unoffered(reply: Result<ProviderResponse, ProviderError>, private: &[&str], case: &str) {
    let error = reply.expect_err(case);
    assert!(
        matches!(&error, ProviderError::UnofferedTool { .. }),
        "{case}: expected the typed unoffered tool error"
    );
    assert!(!error.is_retryable(), "{case}");
    let failure = provider_failure(&error);
    assert_eq!(failure, ProviderFailure::Other, "{case}");
    let detail = error.to_string();
    let debug = format!("{error:?}");
    let safe = failure.to_string();
    assert_eq!(
        detail, "other: provider returned a function not offered in this request",
        "{case}: expected the bounded diagnostic about the request's offered set"
    );
    assert!(
        private.iter().all(|&value| !detail.contains(value)
            && !debug.contains(value)
            && !safe.contains(value)),
        "{case}: unoffered call details leaked in the terminal error"
    );
    assert_native_usage(
        error
            .rejected_usage()
            .unwrap_or_else(|| panic!("{case}: missing verified usage from the rejected reply")),
        case,
    );
}

#[tokio::test]
async fn definitions_are_portable_and_deterministic() {
    let prefix = "x".repeat(64);
    let tools = [
        tool(QUALIFIED),
        tool("connector.team_lookup"),
        tool("连接器.查询"),
        tool(&format!("{prefix}a")),
        tool(&format!("{prefix}b")),
        tool(&prefix),
        tool("_already-OK2"),
    ];
    for (native, model) in Native::fixtures() {
        let (listener, agent) = fixture(model).await;
        let user = [user_message("Look up a record")];
        let mut budget = fresh_budget();
        let names = tools.each_ref().map(|tool| tool.name.as_str());
        let mut requests = Vec::new();
        for _ in 0..2 {
            let chat = agent.chat(&user, &tools, &mut budget);
            let host_names = names.map(str::to_owned);
            let (body, reply) = exchange(&listener, chat, move |body| {
                let aliases = host_names.each_ref().map(|name| wire_name(body, name));
                native.reply(&aliases, Delivery::Buffered)
            })
            .await;
            check_calls(&reply.unwrap().message, &names, false);
            requests.push(body);
        }
        let (first, second) = (&requests[0], &requests[1]);
        assert_eq!(first["tools"].as_array().unwrap().len(), tools.len());
        let mut seen = HashSet::new();
        for tool in &tools {
            let wire = definition(first, &tool.name);
            let name = wire["name"].as_str().unwrap();
            assert!(
                portable(name) && seen.insert(name),
                "invalid or duplicate wire name: {name}"
            );
            assert_eq!(wire["parameters"], tool.input_schema);
            assert_eq!(name, wire_name(second, &tool.name));
            if portable(&tool.name) {
                assert_eq!(name, tool.name);
            }
        }
        let parallel = [QUALIFIED, "连接器.查询"];
        let sink = Events::default();
        let stream = agent.as_streaming().unwrap();
        let chat = stream.chat_stream(&user, &tools, &mut budget, &sink);
        let (_, reply) = exchange(&listener, chat, move |body| {
            native.reply(
                &parallel.map(|name| wire_name(body, name)),
                Delivery::StreamWithoutSteps,
            )
        })
        .await;
        check_calls(&reply.unwrap().message, &parallel, true);
        sink.check_calls(&parallel);
    }
}

#[tokio::test]
async fn forced_and_streamed_calls_keep_host_identity_through_replayed_history() {
    for (native, model) in Native::fixtures() {
        let (listener, agent) = fixture(model).await;
        let user = [user_message("Look up a record")];
        let tools = [tool(QUALIFIED)];
        let mut budget = fresh_budget();
        let forced_chat = agent.chat_forcing_tool(&user, &tools, &mut budget, QUALIFIED);
        let (first, reply) = exchange(&listener, forced_chat, move |body| {
            native.reply(&[wire_name(body, QUALIFIED)], Delivery::Buffered)
        })
        .await;
        let forced = match native {
            Native::Responses => &first["tool_choice"]["name"],
            Native::Interactions => {
                &first["generation_config"]["tool_choice"]["allowed_tools"]["tools"][0]
            }
        };
        assert_eq!(forced, wire_name(&first, QUALIFIED));
        let reply = reply.unwrap();
        assert_native_usage(&reply.token_usage, model);
        let assistant = reply.message;
        check_calls(&assistant, &[QUALIFIED], false);
        let portable_history = wire_name(&first, QUALIFIED);
        let mut hydrated: Message =
            serde_json::from_value(serde_json::to_value(assistant).unwrap()).unwrap();
        for (id, name) in [("old-call", REMOVED), ("portable-call", portable_history)] {
            hydrated.tool_calls.push(ToolCallMessage {
                id: id.into(),
                name: name.into(),
                arguments: json!({}),
            });
        }
        let result = |id: &str| Message {
            role: Role::Tool,
            tool_call_id: Some(id.into()),
            ..user_message("found")
        };
        let [user] = user;
        let history = [
            user,
            hydrated,
            result("call-1"),
            result("old-call"),
            result("portable-call"),
        ];
        let sink = Events::default();
        let stream = agent.as_streaming().unwrap();
        let chat = stream.chat_stream(&history, &tools, &mut budget, &sink);
        let traced = native_telemetry::capture(chat);
        let (second, (reply, telemetry)) = exchange(&listener, traced, move |body| {
            native.reply(&[wire_name(body, QUALIFIED)], Delivery::Stream)
        })
        .await;
        let alias = wire_name(&second, QUALIFIED);
        assert_eq!(history_call(native, &second, "call-1")["name"], alias);
        let old_alias = history_call(native, &second, "old-call")["name"]
            .as_str()
            .unwrap();
        assert!(portable(old_alias) && old_alias != alias && old_alias != portable_history);
        let args = call_arguments(0);
        let wire_args = match native {
            Native::Responses => json!(args.to_string()),
            Native::Interactions => args,
        };
        assert_eq!(
            history_call(native, &second, "call-1")["arguments"],
            wire_args
        );
        for (id, name) in [
            ("call-1", alias),
            ("old-call", old_alias),
            ("portable-call", portable_history),
        ] {
            let expected = match native {
                Native::Responses => {
                    json!({"type":"function_call_output","call_id":id,"output":"found"})
                }
                Native::Interactions => json!({"type":"function_result","name":name,"call_id":id,
                    "result":[{"type":"text","text":"found"}]}),
            };
            assert!(second["input"].as_array().unwrap().contains(&expected));
        }
        let reply = reply.unwrap();
        assert_native_usage(&reply.token_usage, model);
        check_calls(&reply.message, &[QUALIFIED], true);
        sink.check_calls(&[QUALIFIED]);

        let (provider, model) = model.split_once('/').unwrap();
        telemetry.assert_usage(provider, model, [5, 3, 2], "tool_use");
        let logs = telemetry.logs();
        assert!(
            logs.lines()
                .any(|line| line.contains("simulacra.tool.calls=1")
                    && line.contains(&format!("tool_name=\"{QUALIFIED}\"")))
        );
        assert!(!logs.contains(ARGUMENT));
        assert!(logs.split_ascii_whitespace().all(|field| {
            field
                .strip_prefix("tool_name=")
                .is_none_or(|name| ![alias, old_alias].contains(&name.trim_matches('"')))
        }));

        for (id, delivery) in [
            ("portable-call", Delivery::Buffered),
            ("portable-call", Delivery::Stream),
            ("old-call", Delivery::Stream),
        ] {
            let respond = move |body: &Value| {
                let name = history_call(native, body, id)["name"].as_str().unwrap();
                native.reply(&[name], delivery)
            };
            let sink = Events::default();
            let (body, reply) = if delivery.streamed() {
                let chat = stream.chat_stream(&history, &tools, &mut budget, &sink);
                exchange(&listener, chat, respond).await
            } else {
                let chat = agent.chat(&history, &tools, &mut budget);
                exchange(&listener, chat, respond).await
            };
            assert_eq!(
                history_call(native, &body, "portable-call")["name"],
                portable_history
            );
            assert_ne!(wire_name(&body, QUALIFIED), portable_history);
            let echoed = history_call(native, &body, id)["name"].as_str().unwrap();
            assert_unoffered(reply, &[echoed], id);
            sink.assert_empty();
        }
    }
}

#[tokio::test]
async fn alias_resolution_respects_the_current_tool_list() {
    for (native, model) in Native::fixtures() {
        let (listener, agent) = fixture(model).await;
        let user = [user_message("Look up a record")];
        let tools = [tool(QUALIFIED)];
        let mut budget = fresh_budget();
        let chat = agent.chat(&user, &tools, &mut budget);
        let (first, reply) = exchange(&listener, chat, move |body| {
            native.reply(&[wire_name(body, QUALIFIED)], Delivery::Buffered)
        })
        .await;
        check_calls(&reply.unwrap().message, &[QUALIFIED], false);
        let stale = wire_name(&first, QUALIFIED).to_owned();
        let with_collision = [tool(QUALIFIED), tool(&stale)];
        let chat = agent.chat(&user, &with_collision, &mut budget);
        let echoed = stale.clone();
        let (second, result) = exchange(&listener, chat, move |_| {
            native.reply(&[&echoed], Delivery::Buffered)
        })
        .await;
        assert_eq!(wire_name(&second, &stale), stale);
        assert_ne!(wire_name(&second, QUALIFIED), stale);
        check_calls(&result.unwrap().message, &[&stale], false);
        assert!(portable(&stale));
        let prefix = &stale[..stale.len().min(63)];
        let suffix = if stale.ends_with('x') { 'y' } else { 'x' };
        let near_alias = format!("{prefix}{suffix}");
        for (offered, unexpected) in [(tools.as_slice(), near_alias), (&[], stale)] {
            let has_tools = !offered.is_empty();
            let sink = Events::default();
            let stream = agent.as_streaming().unwrap();
            let chat = stream.chat_stream(&user, offered, &mut budget, &sink);
            let echoed = unexpected.clone();
            let (_, reply) = exchange(&listener, chat, move |body| {
                if has_tools {
                    assert_ne!(wire_name(body, QUALIFIED), echoed);
                }
                native.reply(&[&echoed], Delivery::Stream)
            })
            .await;
            assert_unoffered(reply, &[&unexpected], model);
            sink.assert_empty();
        }
    }
}
