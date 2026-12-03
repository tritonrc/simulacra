#[tokio::test]
async fn spawn_invokes_overriding_hooks_synchronously() {
    use simulacra_hooks::{Operation, Phase};

    let hook = Arc::new(s066::SyncInvocationProbe::default());
    let stack = s060_hook_stack(hook.pipeline(&[Operation::Spawn]));
    let acknowledgement = stack
        .tool
        .call(s060_hook_arguments(), &stack.capability)
        .await
        .expect("the before hook should allow spawning");
    let child_id = acknowledgement["child_id"].as_str().expect("child id");
    stack
        .join
        .call(serde_json::json!({"child_id": child_id}), &stack.capability)
        .await
        .expect("child should join");

    hook.assert_invoked(&[(Operation::Spawn, Phase::Before), (Operation::Spawn, Phase::After)]);
    s060_finish_stack(stack).await;
}
