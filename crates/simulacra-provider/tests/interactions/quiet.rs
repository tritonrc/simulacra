use super::*;

fn quiet(status: &str) -> Value {
    interaction(
        status,
        vec![json!({"type":"thought","signature":"quiet-signature"})],
    )
}

async fn replies(body: Value) -> [Result<ProviderResponse, ProviderError>; 2] {
    let buffered = upstream(body.clone());
    let streamed = FakeHttpClient::new(stream::canned_turn(body));
    let mut budget = fresh_budget();
    [
        chat(&*resolved(&buffered.base_url()).agent(), &mut budget).await,
        chat_stream(&*resolved(&streamed.base_url()).agent(), &mut budget).await,
    ]
}

#[tokio::test]
async fn a_model_that_thinks_and_then_says_nothing_ends_its_turn() {
    for reply in replies(quiet("completed")).await {
        let reply = reply.expect("a finished interaction");
        assert_eq!(reply.finish_reason, FinishReason::EndTurn);
        assert_eq!(reply.message.content, "");
        assert!(reply.message.tool_calls.is_empty());
        assert_usage(&reply);
    }
}

#[tokio::test]
async fn a_required_action_without_a_call_is_still_rejected() {
    for reply in replies(quiet("requires_action")).await {
        assert!(matches!(reply, Err(ProviderError::Other(_))), "{reply:?}");
    }
}

#[tokio::test]
async fn an_empty_output_step_is_still_a_missing_answer() {
    let body = interaction("completed", vec![text_step("model_output", "")]);
    for reply in replies(body).await {
        assert!(matches!(reply, Err(ProviderError::Other(_))), "{reply:?}");
    }
}
