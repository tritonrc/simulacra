use serde_json::json;
use simulacra_types::Message;

pub(super) enum HydratedText<'a> {
    Unchanged,
    Edited(&'a str),
    LegacyMarkers,
}

pub(super) fn use_legacy_text_positions(assistant: &mut Message, expected_count: usize) {
    let mut rewritten = 0;
    for block in &mut assistant.provider_content {
        let value = &block.value;
        if value["type"] == "text_position" {
            block.value = json!({
                "type": "text_position",
                "bytes": value["bytes"],
                "phase": value["phase"],
            });
            rewritten += 1;
        }
    }
    assert_eq!(rewritten, expected_count, "rewritten text positions");
}
