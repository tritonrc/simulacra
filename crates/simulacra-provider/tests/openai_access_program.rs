#![cfg(all(feature = "anthropic", feature = "openai", feature = "gemini"))]

#[path = "openai_access_program/errors.rs"]
mod errors;
#[allow(dead_code)]
#[path = "support/native_telemetry.rs"]
mod native_telemetry;
mod support;
#[path = "openai_access_program/telemetry.rs"]
mod telemetry;

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use simulacra_provider::{ModelError, ModelRef, ProviderError, ResolvedModel};
use simulacra_types::{ProviderResponse, ToolDefinition};
use support::{CannedResponse, FakeHttpClient, NullStreamSink, fresh_budget, user_message};

const MODEL: &str = "gpt-access-fixture";
const KEY: &str = "sk-access-fixture-key";
const MODES: [&str; 5] = ["agent", "forced", "side", "agent streamed", "side streamed"];

fn plain(model: &str) -> ResolvedModel {
    native_telemetry::install();
    format!("openai/{model}")
        .parse::<ModelRef>()
        .unwrap()
        .bind(KEY)
        .unwrap()
}

fn at(model: ResolvedModel, server: &FakeHttpClient) -> ResolvedModel {
    model.with_base_url(&server.base_url()).unwrap()
}

fn blue(model: ResolvedModel) -> ResolvedModel {
    model
        .with_daybreak_blue()
        .expect("a direct OpenAI binding accepts Daybreak Blue")
}

fn reply(access_programs: Option<Value>) -> Value {
    let mut reply = json!({
        "id":"resp_access", "status":"completed", "model":MODEL,
        "output":[{"type":"message","role":"assistant","status":"completed",
                   "content":[{"type":"output_text","text":"hi"}]}],
        "incomplete_details":null, "error":null,
        "usage":{"input_tokens":4,"output_tokens":2}
    });
    if let Some(value) = access_programs {
        reply["access_programs"] = value;
    }
    reply
}

/// Answers buffered and streamed requests with the same terminal response.
fn upstream(reply: Value) -> FakeHttpClient {
    upstream_in_turn(vec![reply])
}

/// Serves `replies` in order, repeating the last one.
fn upstream_in_turn(replies: Vec<Value>) -> FakeHttpClient {
    let served = AtomicUsize::new(0);
    FakeHttpClient::responding(move |request| {
        let turn = served.fetch_add(1, Ordering::SeqCst);
        let reply = &replies[turn.min(replies.len() - 1)];
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        if body["stream"] == true {
            let data = json!({"type":"response.completed","response":reply});
            CannedResponse::sse(format!("event: response.completed\ndata: {data}\n\n").into_bytes())
        } else {
            CannedResponse::json(200, reply.clone())
        }
    })
}

async fn call(mode: &str, model: &ResolvedModel) -> Result<ProviderResponse, ProviderError> {
    let client = if mode.starts_with("side") {
        model.side_call()
    } else {
        model.agent()
    };
    let messages = [user_message("inspect")];
    let tools = [ToolDefinition {
        name: "lookup".into(),
        description: "Look up a record".into(),
        input_schema: json!({"type":"object"}),
    }];
    let mut budget = fresh_budget();
    if mode.ends_with("streamed") {
        client
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &tools, &mut budget, &NullStreamSink)
            .await
    } else if mode == "forced" {
        client
            .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
            .await
    } else {
        client.chat(&messages, &tools, &mut budget).await
    }
}

fn sent(server: &FakeHttpClient) -> Vec<Value> {
    let requests = server.requests.lock().unwrap();
    requests
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn every_call_on_a_daybreak_blue_binding_asks_for_the_program() {
    let server = upstream(reply(None));
    let model = at(plain(MODEL), &server);
    let asking = blue(model.clone());
    for mode in MODES {
        call(mode, &model).await.unwrap();
        call(mode, &asking).await.unwrap();
    }
    let bodies = sent(&server);
    assert_eq!(bodies.len(), 2 * MODES.len());
    for (mode, pair) in MODES.into_iter().zip(bodies.chunks(2)) {
        let mut asked = pair[1].clone();
        let program = asked.as_object_mut().unwrap().remove("access_programs");
        assert_eq!(program, Some(json!({"cyber":"daybreak_blue"})), "{mode}");
        // Nothing else about the request may differ.
        assert_eq!(asked, pair[0], "{mode}");
    }
}

#[tokio::test]
async fn a_binding_without_daybreak_blue_sends_no_access_program_field() {
    let server = upstream(reply(None));
    let model = at(plain(MODEL), &server);
    for mode in MODES {
        call(mode, &model).await.unwrap();
    }
    let bodies = sent(&server);
    assert_eq!(bodies.len(), MODES.len());
    for (mode, body) in MODES.into_iter().zip(bodies) {
        assert!(body.get("access_programs").is_none(), "{mode}: {body}");
    }
}

#[tokio::test]
async fn daybreak_blue_survives_a_base_url_override_in_either_order() {
    let unused = upstream(reply(None));
    let server = upstream(reply(None));
    let before = at(blue(plain(MODEL)), &server);
    let after = blue(at(plain(MODEL), &server));
    let moved = at(blue(at(plain(MODEL), &unused)), &server);
    assert!(before == after, "order must not change the binding");
    assert!(moved == after, "a second override keeps the setting");
    for model in [before, after, moved] {
        call("agent", &model).await.unwrap();
    }
    let bodies = sent(&server);
    assert_eq!(bodies.len(), 3);
    for body in bodies {
        assert_eq!(body["access_programs"], json!({"cyber":"daybreak_blue"}));
    }
    assert!(unused.requests.lock().unwrap().is_empty());
}

#[test]
fn bindings_that_differ_only_in_daybreak_blue_are_not_equal() {
    let model = plain(MODEL);
    let asking = blue(model.clone());
    assert!(asking != model);
    assert!(asking == blue(model.clone()));
    assert!(asking == asking.clone());
}

#[test]
fn other_backends_refuse_daybreak_blue() {
    let url = "https://models.example.test";
    let native = |route: &str| route.parse::<ModelRef>().unwrap().bind(KEY).unwrap();
    let bindings = [
        native("anthropic/claude-access-fixture"),
        ResolvedModel::anthropic_with_legacy_context(MODEL, KEY).unwrap(),
        ResolvedModel::anthropic_with_legacy_policy(MODEL, KEY).unwrap(),
        native("gemini/gemini-access-fixture"),
        // A gateway serving an OpenAI model is still not the Responses API.
        ResolvedModel::gateway("gpt-6.3-astra", KEY, url, None, None).unwrap(),
    ];
    for model in bindings {
        let provider = model.provider_name();
        for model in [model.clone(), model.with_base_url(url).unwrap()] {
            let error = model.with_daybreak_blue().expect_err(provider);
            assert!(
                matches!(error, ModelError::UnsupportedAccessProgram),
                "{provider}: {error:?}"
            );
            assert!(!format!("{error} {error:?}").contains(KEY), "{provider}");
        }
    }
}
