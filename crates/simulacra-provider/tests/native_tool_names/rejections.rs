use super::*;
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
    for (native, model) in Native::fixtures() {
        let (_, model_name) = model.split_once('/').unwrap();
        let (listener, agent) = fixture(model).await;
        let messages = [user_message("Look up a record")];
        let tools = [tool(OFFERED)];
        for (mode, delivery) in [
            (Call::Buffered, Delivery::Buffered),
            (Call::Streamed, Delivery::StreamWithoutSteps),
        ] {
            let case = format!("{model} {mode:?}");
            let mut budget = fresh_budget();
            let sink = Events::default();
            let chat = mode.run(agent.as_ref(), &messages, &tools, &mut budget, &sink);
            let (_, (reply, telemetry)) = exchange(&listener, capture(chat), move |_| {
                native.reply_with_malformed_arguments(OFFERED, delivery)
            })
            .await;
            assert!(
                matches!(reply, Err(ProviderError::Other(_))),
                "{case}: expected a protocol error"
            );
            let span = telemetry.chat_span(model_name);
            assert!(span.contains("error.type=\"other\""), "{case}: {span}");
            assert_no_usage(&telemetry, span, &[TOKENS], &case);
        }
    }
}

#[tokio::test]
async fn unoffered_native_calls_are_rejected_before_tool_telemetry_or_deltas() {
    const OFFERED: &str = "lookup";
    const PRIVATE: &str = "private_fixture_probe";
    const CASES: &[(Call, &[&str])] = &[
        (Call::Buffered, &[PRIVATE]),
        (Call::Forced(OFFERED), &[PRIVATE]),
        (Call::Streamed, &[PRIVATE]),
        (Call::Buffered, &[OFFERED, PRIVATE]),
        (Call::Streamed, &[OFFERED, PRIVATE]),
        (Call::Buffered, &[PRIVATE, OFFERED]),
        (Call::Streamed, &[PRIVATE, OFFERED]),
    ];

    assert!(portable(PRIVATE));
    for (native, model) in Native::fixtures() {
        let (listener, agent) = fixture(model).await;
        let user = [user_message("Look up a record")];
        let tools = [tool(OFFERED)];
        for &(mode, names) in CASES {
            let private_index = names.iter().position(|&name| name == PRIVATE).unwrap();
            let case = format!(
                "{model} {mode:?} with {} returned call(s), unoffered at {private_index}",
                names.len()
            );
            let mut budget = fresh_budget();
            let sink = Events::default();
            let delivery = match mode {
                Call::Buffered | Call::Forced(_) => Delivery::Buffered,
                Call::Streamed => Delivery::Stream,
            };
            let chat = mode.run(agent.as_ref(), &user, &tools, &mut budget, &sink);
            let (request, (reply, telemetry)) = exchange(&listener, capture(chat), move |_| {
                native.reply(names, delivery)
            })
            .await;
            assert_eq!(request["tools"].as_array().unwrap().len(), 1, "{case}");
            assert_eq!(wire_name(&request, OFFERED), OFFERED, "{case}");
            let private_id = call_id(private_index, delivery.streamed());
            let private_args = call_arguments(private_index);
            let private = [
                PRIVATE,
                private_id.as_str(),
                private_args["q"].as_str().unwrap(),
            ];
            let is_private = |text: &str| private.iter().any(|&value| text.contains(value));
            assert_unoffered(reply, &private, &case);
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

            let (provider, model_name) = model.split_once('/').unwrap();
            let span = telemetry.chat_span(model_name);
            assert!(
                span.contains("error.type=\"other\""),
                "{case}: missing span error"
            );
            let logs = &telemetry.logs;
            assert!(
                !is_private(logs),
                "{case}: call details leaked in logs or span fields"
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
            assert!(
                attrs.iter().any(|attr| attr.key.as_str() == "error.type" && attr.value.as_str() == "other"),
                "{case}: missing metric error"
            );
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
            assert!(
                !logs.contains("gen_ai.response."),
                "{case}: emitted response metadata"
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
            for metric in CHAT_METRICS {
                assert!(
                    telemetry
                        .metrics
                        .measurements(metric)
                        .all(|(_, attrs)| !is_private(&format!("{attrs:?}"))),
                    "{case}: call details leaked in {metric} attributes"
                );
                assert!(
                    telemetry.metrics.measurements(metric).all(|(_, attrs)| {
                        attrs
                            .iter()
                            .all(|attr| !attr.key.as_str().starts_with("gen_ai.response."))
                    }),
                    "{case}: emitted response metadata in {metric} attributes"
                );
            }
        }
    }
}
