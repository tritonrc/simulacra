use super::*;
use fixture::{RESPONSE_ID, RESPONSE_METADATA, RESPONSE_MODEL, RESPONSE_TEXT};
use rejection_telemetry::{INPUT, OUTPUT, RejectionTelemetry, capture};
use simulacra_provider::{Provider, ResourceBudget};

const DURATION: &str = "gen_ai.client.operation.duration";
const TOKENS: &str = "gen_ai.client.token.usage";
const CHAT_METRICS: [&str; 5] = [
    DURATION,
    TOKENS,
    "simulacra.context.cache.read_tokens",
    "simulacra.context.cache.write_tokens",
    "simulacra.context.cache.hit_ratio",
];

#[derive(Clone, Copy, Debug)]
enum Call {
    Buffered,
    Forced(&'static str),
    Streamed,
}

impl Call {
    async fn run(
        self,
        agent: &dyn Provider,
        messages: &[Message],
        tools: &[ToolDefinition],
        budget: &mut ResourceBudget,
        sink: &Events,
    ) -> Result<ProviderResponse, ProviderError> {
        match self {
            Self::Buffered => agent.chat(messages, tools, budget).await,
            Self::Forced(name) => agent.chat_forcing_tool(messages, tools, budget, name).await,
            Self::Streamed => {
                agent
                    .as_streaming()
                    .unwrap()
                    .chat_stream(messages, tools, budget, sink)
                    .await
            }
        }
    }
}

#[track_caller]
fn assert_no_usage(telemetry: &RejectionTelemetry, span: &str, metrics: &[&str], case: &str) {
    assert!(
        !span.contains(INPUT) && !span.contains(OUTPUT),
        "{case}: {span}"
    );
    assert!(
        telemetry.usage.input.is_empty() && telemetry.usage.output.is_empty(),
        "{case}: recorded span usage"
    );
    for metric in metrics {
        assert!(
            telemetry.metrics.measurements(metric).next().is_none(),
            "{case}: recorded {metric}"
        );
    }
}

#[tokio::test]
async fn invalid_tool_requests_are_rejected_before_transport() {
    const DECLARED: &str = "private.connector.declared";
    const MISSING: &str = "private.connector.undeclared";

    for (_, model) in Native::fixtures() {
        let (provider, model_name) = model.split_once('/').unwrap();
        let messages = [user_message("Look up a record")];
        let declared = [tool(DECLARED)];
        let duplicates = [tool(DECLARED), tool(DECLARED)];
        for (mode, tools) in [
            (Call::Buffered, duplicates.as_slice()),
            (Call::Streamed, duplicates.as_slice()),
            (Call::Forced(MISSING), declared.as_slice()),
        ] {
            let case = format!("{model} {mode:?}");
            let (listener, agent) = fixture(model).await;
            let mut budget = fresh_budget();
            let sink = Events::default();
            let chat = mode.run(agent.as_ref(), &messages, tools, &mut budget, &sink);
            let (reply, telemetry) = fixture::without_connection(listener, capture(chat)).await;
            let Err(error @ ProviderError::BadRequest(_)) = reply else {
                panic!("{case}: expected a local BadRequest");
            };
            assert!(!error.is_retryable(), "{case}");
            assert!(error.rejected_usage().is_none(), "{case}");
            let span = telemetry.chat_span(model_name);
            assert!(span.contains("error.type=\"bad_request\""), "{span}");
            assert!(
                span.contains(&format!("gen_ai.provider.name=\"{provider}\"")),
                "{span}"
            );
            assert!(
                telemetry.logs.lines().any(|line| {
                    line.trim_start().starts_with("ERROR ")
                        && line.contains("error_type=\"bad_request\"")
                }),
                "{case}: missing error log"
            );
            for private in [DECLARED, MISSING] {
                assert!(
                    !error.to_string().contains(private),
                    "{case}: name leaked in Display"
                );
                assert!(
                    !format!("{error:?}").contains(private),
                    "{case}: name leaked in Debug"
                );
                assert!(
                    !telemetry.logs.contains(private),
                    "{case}: name leaked in logs or span fields"
                );
            }
            assert_no_usage(&telemetry, span, &CHAT_METRICS, &case);
            assert!(
                sink.0.into_inner().unwrap().is_empty(),
                "{case}: emitted a stream event"
            );
        }
    }
}

#[tokio::test]
async fn malformed_native_calls_do_not_record_reply_usage() {
    const OFFERED: &str = "lookup";
    const CASES: &[(Call, Delivery, &[&str])] = &[
        (Call::Buffered, Delivery::Buffered, &[OFFERED]),
        (Call::Streamed, Delivery::StreamWithoutSteps, &[OFFERED]),
        (
            Call::Buffered,
            Delivery::Buffered,
            &["unoffered_before_corruption", OFFERED],
        ),
    ];
    for (native, model) in Native::fixtures() {
        let (_, model_name) = model.split_once('/').unwrap();
        let (listener, agent) = fixture(model).await;
        let messages = [user_message("Look up a record")];
        let tools = [tool(OFFERED)];
        for &(mode, delivery, names) in CASES {
            let case = format!("{model} {mode:?} with {} returned call(s)", names.len());
            let mut budget = fresh_budget();
            let sink = Events::default();
            let chat = mode.run(agent.as_ref(), &messages, &tools, &mut budget, &sink);
            let (_, (reply, telemetry)) = exchange(&listener, capture(chat), move |_| {
                native.reply_with_malformed_arguments(names, delivery)
            })
            .await;
            assert!(
                matches!(&reply, Err(ProviderError::Other(_))),
                "{case}: expected a protocol error"
            );
            assert!(reply.unwrap_err().rejected_usage().is_none(), "{case}");
            let span = telemetry.chat_span(model_name);
            assert!(span.contains("error.type=\"other\""), "{case}: {span}");
            assert_no_usage(&telemetry, span, &CHAT_METRICS[1..], &case);
        }
    }
}

#[tokio::test]
async fn unoffered_native_calls_are_rejected_before_tool_telemetry_or_deltas() {
    const OFFERED: &str = "lookup";
    const PRIVATE: &str = "private_fixture_probe";
    const CASES: &[(Call, Delivery, &[&str])] = &[
        (Call::Buffered, Delivery::Buffered, &[PRIVATE]),
        (Call::Forced(OFFERED), Delivery::Buffered, &[PRIVATE]),
        (Call::Streamed, Delivery::Stream, &[PRIVATE]),
        (Call::Buffered, Delivery::Buffered, &[OFFERED, PRIVATE]),
        (Call::Streamed, Delivery::Stream, &[OFFERED, PRIVATE]),
        (Call::Buffered, Delivery::Buffered, &[PRIVATE, OFFERED]),
        (Call::Streamed, Delivery::Stream, &[PRIVATE, OFFERED]),
        (Call::Streamed, Delivery::StreamEof, &[PRIVATE]),
    ];

    assert!(portable(PRIVATE));
    for (native, model) in Native::fixtures() {
        let (provider, model_name) = model.split_once('/').unwrap();
        let user = [user_message("Look up a record")];
        let tools = [tool(OFFERED)];
        for &(mode, delivery, names) in CASES {
            let private_index = names.iter().position(|&name| name == PRIVATE).unwrap();
            let case = format!(
                "{model} {mode:?}/{delivery:?} with {} returned call(s), unoffered at {private_index}",
                names.len()
            );
            let (listener, agent) = fixture(model).await;
            let mut budget = fresh_budget();
            budget.used_tokens = 17;
            budget.used_turns = 2;
            budget.used_cost = 7.into();
            let before = serde_json::to_value(&budget).unwrap();
            let sink = Events::default();
            let chat = mode.run(agent.as_ref(), &user, &tools, &mut budget, &sink);
            let (request, (reply, telemetry)) = exchange(&listener, capture(chat), move |_| {
                native.reply(names, delivery)
            })
            .await;
            let extra = listener.into_std().unwrap().accept();
            assert!(
                matches!(extra, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "{case}: unexpected second HTTP request"
            );
            assert_eq!(serde_json::to_value(&budget).unwrap(), before, "{case}");
            assert_eq!(request["model"], model_name, "{case}");
            assert_eq!(request["tools"].as_array().unwrap().len(), 1, "{case}");
            assert_eq!(wire_name(&request, OFFERED), OFFERED, "{case}");
            let private_id = call_id(private_index, delivery.streamed());
            let private_args = call_arguments(private_index);
            let private = [
                PRIVATE,
                private_id.as_str(),
                private_args["q"].as_str().unwrap(),
                RESPONSE_ID,
                RESPONSE_MODEL,
                RESPONSE_TEXT,
                RESPONSE_METADATA,
            ];
            let is_private = |text: &str| private.iter().any(|&value| text.contains(value));
            if delivery.streamed() && names.len() == 1 {
                sink.assert_empty();
            } else if delivery.streamed() {
                let offered_index = names.iter().position(|&name| name == OFFERED).unwrap();
                let events = sink.0.into_inner().unwrap();
                assert!(
                    !is_private(&format!("{events:?}")),
                    "{case}: stream leaked call details"
                );
                let mut arguments = String::new();
                for event in events {
                    if let ProviderStreamEvent::ToolCallDelta {
                        index,
                        arguments_delta,
                        ..
                    } = event
                    {
                        assert_eq!(
                            usize::try_from(index).unwrap(),
                            offered_index,
                            "{case}: streamed an unoffered call delta"
                        );
                        arguments.push_str(&arguments_delta);
                    }
                }
                assert!(
                    !is_private(&arguments),
                    "{case}: stream leaked call arguments"
                );
            }

            let span = telemetry.chat_span(model_name);
            assert!(
                span.contains(&format!("gen_ai.request.model=\"{model_name}\""))
                    && span.contains(&format!("gen_ai.provider.name=\"{provider}\"")),
                "{case}: missing requested model or provider in {span}"
            );
            assert!(
                span.contains("error.type=\"other\""),
                "{case}: missing span error"
            );
            let logs = &telemetry.logs;
            assert!(
                logs.lines()
                    .any(|line| line.trim_start().starts_with("ERROR ")
                        && line.contains("error_type=\"other\"")),
                "{case}: missing non-retryable error log"
            );
            assert!(
                !is_private(logs),
                "{case}: call details leaked in logs or span fields"
            );
            assert!(
                !logs.contains("gen_ai.response."),
                "{case}: emitted response metadata"
            );
            assert!(
                !logs.contains("simulacra.tool.calls"),
                "{case}: emitted a tool call event"
            );
            let mut durations = telemetry.metrics.measurements(DURATION);
            let (duration, attrs) = durations.next().expect("HTTP attempt metric");
            assert!(duration.is_finite() && duration >= 0.0, "{case}");
            assert!(
                durations.next().is_none(),
                "{case}: duplicate HTTP attempt metric"
            );
            for (key, value) in [
                ("gen_ai.operation.name", "chat"),
                ("gen_ai.provider.name", provider),
                ("gen_ai.request.model", model_name),
                ("error.type", "other"),
            ] {
                assert!(
                    attrs
                        .iter()
                        .any(|attr| attr.key.as_str() == key && attr.value.as_str() == value),
                    "{case}: missing {key}={value} on duration"
                );
            }
            for metric in CHAT_METRICS {
                for (_, attrs) in telemetry.metrics.measurements(metric) {
                    assert!(
                        !is_private(&format!("{attrs:?}")),
                        "{case}: call details leaked in {metric} attributes"
                    );
                    assert!(
                        attrs
                            .iter()
                            .all(|attr| !attr.key.as_str().starts_with("gen_ai.response.")),
                        "{case}: emitted response metadata in {metric} attributes"
                    );
                }
            }
            if matches!(delivery, Delivery::StreamEof) {
                let error = reply.expect_err(&case);
                assert!(
                    matches!(&error, ProviderError::Other(detail)
                        if detail == "provider stream ended without a terminal event"),
                    "{case}: expected a missing terminal event error"
                );
                assert!(
                    error.rejected_usage().is_none(),
                    "{case}: attached interim usage"
                );
                assert_no_usage(&telemetry, span, &CHAT_METRICS[1..], &case);
                continue;
            }
            assert_eq!(
                telemetry.usage.input,
                [5],
                "{case}: numeric input tokens on chat span"
            );
            assert_eq!(
                telemetry.usage.output,
                [3],
                "{case}: numeric output tokens on chat span"
            );
            let tokens: Vec<_> = telemetry.metrics.measurements(TOKENS).collect();
            assert_eq!(
                tokens.len(),
                2,
                "{case}: expected one input and one output sample"
            );
            for (kind, expected) in [("input", 5.0), ("output", 3.0)] {
                assert!(
                    tokens.iter().any(|(count, attrs)| {
                        *count == expected
                            && [
                                ("gen_ai.token.type", kind),
                                ("gen_ai.operation.name", "chat"),
                                ("gen_ai.provider.name", provider),
                                ("gen_ai.request.model", model_name),
                            ]
                            .into_iter()
                            .all(|(key, value)| {
                                attrs.iter().any(|attr| {
                                    attr.key.as_str() == key && attr.value.as_str() == value
                                })
                            })
                    }),
                    "{case}: missing {kind} token sample with value {expected}"
                );
            }
            assert_unoffered(reply, &private, &case);
        }
    }
}
