use serde_json::json;
use simulacra_types::FinishReason;

#[test]
fn typed_finish_reasons_keep_their_canonical_telemetry_labels() {
    for (reason, expected) in [
        (FinishReason::EndTurn, "end_turn"),
        (FinishReason::ToolUse, "tool_use"),
        (FinishReason::MaxTokens, "max_tokens"),
        (FinishReason::StopSequence, "stop_sequence"),
        (FinishReason::Refusal, "refusal"),
    ] {
        let label: &'static str = reason.telemetry_label();
        assert_eq!(label, expected, "{reason:?}");
        assert_eq!(reason.as_raw(), expected);
        let encoded = serde_json::to_value(&reason).unwrap();
        assert_eq!(encoded, json!(expected));
        assert_eq!(
            serde_json::from_value::<FinishReason>(encoded).unwrap(),
            reason
        );
    }
}

#[test]
fn other_finish_reasons_keep_only_exact_public_telemetry_labels() {
    for code in [
        "pause_turn",
        "model_context_window_exceeded",
        "function_call",
        "missing",
    ] {
        assert_eq!(FinishReason::Other(code.into()).telemetry_label(), code);
        for near_miss in [
            code.to_ascii_uppercase(),
            format!(" {code}"),
            format!("{code}-suffix"),
        ] {
            assert_eq!(
                FinishReason::Other(near_miss.clone()).telemetry_label(),
                "other",
                "{near_miss:?}"
            );
        }
    }
}

#[test]
fn other_finish_reasons_cannot_impersonate_typed_telemetry_labels() {
    for raw in [
        "end_turn",
        "tool_use",
        "max_tokens",
        "stop_sequence",
        "refusal",
        "EndTurn",
        "",
        "private-stop-marker",
    ] {
        assert_eq!(
            FinishReason::Other(raw.into()).telemetry_label(),
            "other",
            "{raw:?}"
        );
    }
}

#[test]
fn other_finish_reasons_preserve_raw_values_and_serde_identity() {
    for raw in [
        "private-stop-marker",
        " leading \"raw\" 🧪\n",
        "tool_use",
        "pause_turn",
    ] {
        let reason = FinishReason::Other(raw.into());
        assert_eq!(reason.as_raw(), raw);
        let encoded = serde_json::to_value(&reason).unwrap();
        assert_eq!(encoded, json!({"other": raw}));
        assert_eq!(
            serde_json::from_value::<FinishReason>(encoded).unwrap(),
            reason
        );
    }
    assert_ne!(
        FinishReason::Other("tool_use".into()),
        FinishReason::ToolUse
    );
    assert_ne!(
        FinishReason::Other("private-stop-marker".into()),
        FinishReason::Other("different-private-stop-marker".into())
    );
}
