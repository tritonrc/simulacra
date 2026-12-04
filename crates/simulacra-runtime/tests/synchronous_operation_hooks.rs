use std::future::{Future, ready};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::pin::Pin;
use std::sync::Arc;

use simulacra_context::SlidingWindowStrategy;
use simulacra_hooks::{Operation, Phase};
use simulacra_http::{HttpClient, HttpRequest, UreqHttpClient};
use simulacra_runtime::{AgentLoop, AgentLoopConfig, InMemoryJournalStorage};
use simulacra_tool::ToolRegistry;
use simulacra_types::{
    AgentId, ExitReason, FinishReason, Message, Provider, ProviderError, ProviderResponse,
    ResourceBudget, Role, ToolDefinition,
};

#[path = "support/s066.rs"]
mod s066;
use s066::SyncInvocationProbe;

struct ReplyProvider;

impl Provider for ReplyProvider {
    fn chat<'a>(
        &'a self,
        _messages: &'a [Message],
        _tools: &'a [ToolDefinition],
        _budget: &'a mut ResourceBudget,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>> {
        Box::pin(ready(Ok(ProviderResponse {
            message: Message {
                role: Role::Assistant,
                content: "done".into(),
                tool_calls: vec![],
                tool_call_id: None,
                provider_content: vec![],
            },
            token_usage: Default::default(),
            finish_reason: FinishReason::EndTurn,
            provider_response_id: None,
            model: "test-model".into(),
        })))
    }
}

#[tokio::test]
async fn llm_and_stop_invoke_overriding_hooks_synchronously() {
    let hook = Arc::new(SyncInvocationProbe::default());
    let pipeline = hook.pipeline(&[Operation::Llm, Operation::Stop]);
    let mut agent = AgentLoop::new(
        AgentLoopConfig {
            agent_id: AgentId("s066-sync-agent".into()),
            system_prompt: "Test prompt.".into(),
            model: "test-model".into(),
            max_turns: 2,
            capability: Default::default(),
            context_token_limit: None,
        },
        Box::new(ReplyProvider),
        ToolRegistry::new(),
        Box::new(SlidingWindowStrategy::new()),
        Arc::new(InMemoryJournalStorage::new()),
        ResourceBudget::new(1000, 2, rust_decimal::Decimal::ZERO, 0),
        None,
        Some(Arc::new(pipeline)),
    );

    assert_eq!(
        agent.run("reply").await.unwrap().exit_reason,
        ExitReason::Complete
    );
    hook.assert_invoked(&[
        (Operation::Llm, Phase::Before),
        (Operation::Llm, Phase::After),
        (Operation::Stop, Phase::Before),
    ]);
}

#[test]
fn http_request_invokes_overriding_hooks_synchronously() {
    let hook = Arc::new(SyncInvocationProbe::default());
    let pipeline = hook.pipeline(&[Operation::HttpRequest]);
    let client = UreqHttpClient::with_pipeline(2000, 0, Some(Arc::new(pipeline)));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() != 0 && line != "\r\n" {
            line.clear();
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });
    let response = client.execute(&HttpRequest {
        url: format!("http://{addr}/"),
        method: "GET".into(),
        headers: vec![],
        body: None,
        timeout_ms: None,
        max_redirects: None,
    });

    assert_eq!(response.unwrap().body, b"ok");
    server.join().unwrap();
    hook.assert_invoked(&[
        (Operation::HttpRequest, Phase::Before),
        (Operation::HttpRequest, Phase::After),
    ]);
}

#[cfg(feature = "spawn")]
#[test]
fn vfs_write_invokes_overriding_hooks_synchronously() {
    use simulacra_runtime::HookedVfsLayer;
    use simulacra_types::{TenantId, VirtualFs};
    use simulacra_vfs::MemoryFs;

    let hook = Arc::new(SyncInvocationProbe::default());
    let pipeline = hook.pipeline(&[Operation::VfsWrite]);
    let layer = HookedVfsLayer::new(
        TenantId::parse("tenant-a").unwrap(),
        Arc::new(MemoryFs::new()),
        Arc::new(pipeline),
    );

    layer.write("/note", b"saved").unwrap();
    assert_eq!(layer.read("/note").unwrap(), b"saved");
    hook.assert_invoked(&[(Operation::VfsWrite, Phase::Before)]);
}
