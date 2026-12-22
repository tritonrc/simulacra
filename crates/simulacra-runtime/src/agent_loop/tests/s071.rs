use super::*;
use serde_json::{Value, json};
use simulacra_hooks::{HookModule, Operation};
use simulacra_types::{ProviderStreamSink, StreamingProvider};

mod boundaries;
mod live;
mod pressure;

const TASK: &str = "inspect private.txt";

fn lookup() -> ProviderResponse {
    let mut reply = tool_call_response("echo", json!({"query": "alpha"}));
    reply
        .message
        .provider_content
        .push(simulacra_types::ProviderContentBlock {
            provider: "anthropic".into(),
            value: json!({"type":"redacted_thinking","data":"opaque-A"}),
        });
    reply
}

type Reply<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ProviderResponse, ProviderError>> + Send + 'a>,
>;

pub(super) struct Stream {
    pub(super) scripted: CapturingSequencedProvider,
    pub(super) cancel: Option<crate::CancellationToken>,
}

impl Provider for Stream {
    fn as_streaming(&self) -> Option<&dyn StreamingProvider> {
        Some(self)
    }

    fn chat<'a>(
        &'a self,
        _: &'a [Message],
        _: &'a [ToolDefinition],
        _: &'a mut ResourceBudget,
    ) -> Reply<'a> {
        panic!("expected streaming dispatch")
    }
}

impl StreamingProvider for Stream {
    fn chat_stream<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [ToolDefinition],
        budget: &'a mut ResourceBudget,
        sink: &'a dyn ProviderStreamSink,
    ) -> Reply<'a> {
        Box::pin(async move {
            let response = self.scripted.chat(messages, tools, budget).await?;
            if !response.message.content.is_empty() {
                sink.emit(simulacra_types::ProviderStreamEvent::TextDelta {
                    text: response.message.content.clone(),
                });
            }
            if let Some(token) = &self.cancel {
                token.signal();
            }
            Ok(response)
        })
    }
}

struct Scenario {
    responses: Vec<ProviderResponse>,
    streaming: bool,
    cancellation: Option<crate::CancellationToken>,
    strategy: Box<dyn ContextStrategy>,
    replay: Option<Vec<JournalEntry>>,
    policy: Option<Arc<dyn HookModule>>,
    tools: ToolRegistry,
    config: AgentLoopConfig,
    budget: ResourceBudget,
}

impl Default for Scenario {
    fn default() -> Self {
        let mut tools = ToolRegistry::new();
        tools.register(Box::new(EchoTool)).unwrap();
        Self {
            responses: vec![lookup(), text_response("done")],
            streaming: false,
            cancellation: None,
            strategy: Box::new(PassthroughContext),
            replay: None,
            policy: None,
            tools,
            config: default_config(),
            budget: default_budget(),
        }
    }
}

struct Run {
    requests: Vec<Vec<Message>>,
    after: Vec<Value>,
    entries: Vec<JournalEntry>,
    output: AgentLoopOutput,
}

impl Run {
    fn flags(&self) -> Vec<Value> {
        self.after
            .iter()
            .map(|ctx| ctx["request_complete"].clone())
            .collect()
    }
}

impl Scenario {
    async fn run(self) -> Run {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let scripted = CapturingSequencedProvider {
            responses: Mutex::new(self.responses),
            calls: calls.clone(),
        };
        let provider: Box<dyn Provider> = if self.streaming {
            Box::new(Stream {
                scripted,
                cancel: self.cancellation.clone(),
            })
        } else {
            Box::new(scripted)
        };
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let mut pipeline = HookPipeline::new();
        // After-hooks run in reverse, so record the reply before a policy can kill it.
        if let Some(policy) = self.policy {
            pipeline.add(Operation::Llm, policy);
        }
        pipeline.add(
            Operation::Llm,
            Arc::new(RecordingLlmAfterHook {
                after_contexts: contexts.clone(),
            }),
        );
        let journal = Arc::new(InMemoryJournalStorage::new());
        let id = self.config.agent_id.clone();
        let mut agent = AgentLoop::with_clock_and_replay(
            self.config,
            provider,
            self.tools,
            self.strategy,
            journal.clone(),
            self.budget,
            Box::new(FixedClock(1)),
            self.replay,
        );
        agent.pipeline = Some(Arc::new(pipeline));
        if let Some(token) = self.cancellation {
            agent.set_cancellation_token(token);
        }
        let output = agent.run(TASK).await.unwrap();
        Run {
            requests: std::mem::take(&mut *calls.lock().unwrap()),
            after: std::mem::take(&mut *contexts.lock().unwrap()),
            entries: journal.read_all(&id).unwrap(),
            output,
        }
    }
}
