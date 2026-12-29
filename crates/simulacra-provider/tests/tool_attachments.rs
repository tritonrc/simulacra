#![cfg(any(feature = "anthropic", feature = "openai", feature = "gemini"))]

mod support;

#[cfg(any(feature = "openai", feature = "gemini"))]
use serde_json::Value;
use serde_json::json;
use simulacra_provider::{ModelRef, ResolvedModel};
use simulacra_types::{Message, ProviderContentBlock, Role, ToolCallMessage};
use support::{CannedResponse, FakeHttpClient, fresh_budget, user_message};

const KEY: &str = "s078-fixture-key";
const MEDIA: &str = "image/png";
const INLINE: &str = "U0BPSU5MSU5F";
const PRIVATE_IMAGE: &str = "QVNTSVNUQU5ULVBSSVZBVEU=";
const FILE_ID: &str = "file_s078_private";

fn bind(reference: &str, key: &str, endpoint: &str) -> ResolvedModel {
    reference
        .parse::<ModelRef>()
        .unwrap()
        .bind(key)
        .unwrap()
        .with_base_url(endpoint)
        .unwrap()
}

fn replay_history(file_id: &str) -> [Message; 3] {
    let result = Message {
        role: Role::Tool,
        tool_call_id: Some("shot_1".into()),
        provider_content: vec![
            ProviderContentBlock::inline_image(MEDIA, INLINE),
            ProviderContentBlock::file_image(file_id),
        ],
        ..user_message("Screenshot captured")
    };
    [
        user_message("Take a screenshot"),
        Message {
            role: Role::Assistant,
            tool_calls: vec![ToolCallMessage {
                id: "shot_1".into(),
                name: "screenshot".into(),
                arguments: json!({}),
            }],
            // Image-shaped data in assistant history is private, even with the legacy tag.
            provider_content: vec![ProviderContentBlock::inline_image(MEDIA, PRIVATE_IMAGE)],
            ..user_message("")
        },
        serde_json::from_slice(&serde_json::to_vec(&result).unwrap()).unwrap(),
    ]
}

#[test]
fn helpers_keep_the_legacy_tool_image_shape() {
    let legacy = json!([
        {"provider":"anthropic","value":{"type":"image","source":{
            "type":"base64","media_type":MEDIA,"data":INLINE
        }}},
        {"provider":"anthropic","value":{"type":"image","source":{
            "type":"file","file_id":FILE_ID
        }}}
    ]);
    let [_, _, result] = replay_history(FILE_ID);
    let decoded: Vec<ProviderContentBlock> = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(decoded, result.provider_content);
    let encoded = serde_json::to_value(&result.provider_content).unwrap();
    assert_eq!(encoded, legacy);
}

#[cfg(any(feature = "openai", feature = "gemini"))]
#[tokio::test]
async fn inline_only_bindings_replay_helper_images_without_private_data() {
    #[cfg(feature = "openai")]
    let data_url = format!("data:{MEDIA};base64,{INLINE}");
    let routes = [
        #[cfg(feature = "openai")]
        ("gateway", data_url.as_str()),
        #[cfg(feature = "openai")]
        ("openai/gpt-s078", data_url.as_str()),
        #[cfg(feature = "gemini")]
        ("gemini/gemini-2.5-flash", INLINE),
    ];
    let history = replay_history(FILE_ID);
    for (route, image_data) in routes {
        let fake = FakeHttpClient::new(CannedResponse::json(
            400,
            json!({"error":{"message":"fixture rejection"}}),
        ));
        let origin = fake.base_url();
        let model = match route {
            #[cfg(feature = "openai")]
            "gateway" => ResolvedModel::gateway("vendor/model", KEY, &origin, None, None).unwrap(),
            _ => bind(route, KEY, &origin),
        };
        assert!(model.file_store().is_none(), "{route}");

        let reply = model.agent().chat(&history, &[], &mut fresh_budget()).await;
        assert!(
            matches!(reply, Err(simulacra_types::ProviderError::BadRequest(_))),
            "{route}"
        );
        let raw = String::from_utf8(fake.first_request().body).unwrap();
        let body: Value = serde_json::from_str(&raw).unwrap();
        match route {
            "gateway" => assert!(raw.contains(r#""type":"image_url""#)),
            "openai/gpt-s078" => {
                let image = tool_image(&body, "function_call_output", "output", "input_image");
                assert_eq!(image["image_url"], image_data);
            }
            "gemini/gemini-2.5-flash" => {
                let image = tool_image(&body, "function_result", "result", "image");
                assert_eq!(image["mime_type"], MEDIA);
                assert_eq!(image["data"], image_data);
            }
            _ => unreachable!(),
        }
        assert_eq!(raw.matches(image_data).count(), 1, "{route}");
        for private in [FILE_ID, PRIVATE_IMAGE] {
            assert!(!raw.contains(private), "{route} sent private data");
        }
    }
}

#[cfg(any(feature = "openai", feature = "gemini"))]
fn tool_image<'a>(
    body: &'a Value,
    result_type: &str,
    content: &str,
    image_type: &str,
) -> &'a Value {
    let result = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == result_type && item["call_id"] == "shot_1")
        .expect("expected a result for shot_1");
    result[content]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == image_type)
        .expect("expected an image inside the tool result")
}

#[cfg(feature = "anthropic")]
#[path = "tool_attachments/anthropic.rs"]
mod anthropic;
