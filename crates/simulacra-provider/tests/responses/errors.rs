use super::*;

#[tokio::test]
async fn output_budget_requires_at_least_sixteen_remaining_tokens() {
    let server = FakeHttpClient::new(CannedResponse::json(
        200,
        response(json!([text_item("hi")])),
    ));
    let model = model_at(&server.base_url());
    let agent = model.agent();
    let side = model.side_call();
    let messages = [user_message("inspect")];
    let tools = [lookup()];
    let mut budget = fresh_budget();
    budget.used_tokens = budget.max_tokens - 15;
    let before = serde_json::to_value(&budget).unwrap();
    let rejected = [
        agent.chat(&messages, &tools, &mut budget).await,
        side.chat(&messages, &tools, &mut budget).await,
        agent
            .chat_forcing_tool(&messages, &tools, &mut budget, "lookup")
            .await,
        agent
            .as_streaming()
            .unwrap()
            .chat_stream(&messages, &tools, &mut budget, &support::NullStreamSink)
            .await,
    ];
    assert!(server.requests.lock().unwrap().is_empty());
    assert_eq!(serde_json::to_value(&budget).unwrap(), before);
    for result in rejected {
        let error = result.unwrap_err();
        assert!(error.rejected_usage().is_none());
        let ProviderError::BudgetExhausted(error) = error else {
            panic!("expected budget exhaustion with 15 tokens remaining");
        };
        assert_eq!(error.limit, budget.max_tokens.to_string());
        assert_eq!(error.used, budget.used_tokens.to_string());
    }

    budget.used_tokens -= 1;
    let before = serde_json::to_value(&budget).unwrap();
    let reply = agent.chat(&messages, &tools, &mut budget).await.unwrap();
    assert_usage(&reply);
    assert_eq!(serde_json::to_value(&budget).unwrap(), before);
    assert_eq!(body(&server.first_request())["max_output_tokens"], 16);
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn rejects_malformed_responses_without_echoing_payloads() {
    let mut no_status = response(json!([text_item(RAW)]));
    no_status.as_object_mut().unwrap().remove("status");
    let mut unknown_status = no_status.clone();
    unknown_status["status"] = json!(RAW);
    let mut unknown_stop = no_status.clone();
    unknown_stop["status"] = json!("incomplete");
    unknown_stop["incomplete_details"] = json!({"reason":RAW});
    let mut missing_id = function("fc_a", "call_a", "{}");
    missing_id.as_object_mut().unwrap().remove("call_id");
    let mut no_usage = response(json!([text_item(RAW)]));
    no_usage.as_object_mut().unwrap().remove("usage");
    let mut invalid_usage = no_usage.clone();
    invalid_usage["usage"] = json!({"input_tokens": 24, "output_tokens": RAW});
    let mut excessive_cache = response(json!([text_item(RAW)]));
    excessive_cache["usage"]["input_tokens_details"]["cached_tokens"] = json!(25);
    let mut no_output = response(json!([]));
    no_output.as_object_mut().unwrap().remove("output");
    for payload in [
        no_status,
        unknown_status,
        unknown_stop,
        response(json!([function("fc_a", "call_a", RAW)])),
        response(json!([missing_id])),
        response(json!([function("fc_a", "", "{}")])),
        response(json!([
            function("fc_a", "call_a", "{}"),
            function("fc_b", "call_a", "{}")
        ])),
        response(json!({"unexpected":RAW})),
        no_output,
        no_usage,
        invalid_usage,
        excessive_cache,
    ] {
        let server = FakeHttpClient::new(CannedResponse::json(200, payload));
        let error = chat(&*model_at(&server.base_url()).agent())
            .await
            .unwrap_err();
        assert!(error.rejected_usage().is_none());
        assert_private(&format!("{error} {error:?}"));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn redirects_never_contact_the_target() {
    let target = FakeHttpClient::new(CannedResponse::json(
        200,
        response(json!([text_item("hi")])),
    ));
    let mut redirect = CannedResponse::json(307, json!({"error":{"message":KEY}}));
    redirect
        .headers
        .push(("location".into(), target.base_url()));
    let server = FakeHttpClient::new(redirect);
    let error = chat(&*model_at(&server.base_url()).agent())
        .await
        .unwrap_err();
    assert!(error.rejected_usage().is_none());
    assert_private(&format!("{error} {error:?}"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(target.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_truncated_http_body_cannot_succeed_with_a_valid_json_prefix() {
    let mut canned = CannedResponse::json(200, response(json!([text_item("hi")])));
    canned.headers.push((
        "content-length".into(),
        (canned.body.len() + 32).to_string(),
    ));
    let server = FakeHttpClient::new(canned);
    let error = chat(&*model_at(&server.base_url()).agent())
        .await
        .unwrap_err();
    assert!(error.rejected_usage().is_none());
    assert_private(&format!("{error} {error:?}"));
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}
