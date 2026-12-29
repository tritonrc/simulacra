# S093 — Account for rejected replies without dispatching them

Crates: simulacra-runtime and simulacra-hooks. Extends S080 and S092.
An invalid choice may still cost tokens. A host that meters live replies
needs those counts even if the unsafe reply is never returned to the loop.

## Acceptance

- [ ] When a live provider error carries verified `rejected_usage()`,
  charge its logical input and output tokens once to the running loop
  and shared budget. Preserve concurrent charges, saturating arithmetic,
  and the existing run token metric. Do not count cache reads and writes
  a second time. Do not increment completed turns or record a successful
  model response. This applies to streaming and nonstreaming clients.
- [ ] Add an optional, synchronous, non-vetoing observer to `HookModule`.
  Use `observe_rejected_usage(&self, agent_id: &str, request_model: &str,
  request_provider: Option<&'static str>, usage: &TokenUsage)`.
  Its default is inert. Notify registered LLM observers once with the agent
  ID, request model, provider from the profile when available and the
  normalized usage. No model content, invocation data, IDs from the API,
  credentials or error strings are available to that observer. It must
  not require all existing hooks to understand another response shape.
- [ ] Preserve the non-retryable error and existing cancellation and
  governance ordering. Do not call regular success hooks, make a tool
  available for dispatch, append an assistant message, or record a reply
  in the journal. Never notify for replay, an ordinary successful reply,
  a local rejection, an incomplete stream or an error without usage.
  A provider error without a profile still carries usage if known.

## Observability

Keep the original S007 failure and S009 agent signals. Do not emit an
additional provider call, completion, or new metric label. A host can
record the known counts using the observer without inferring a provider
from the model ID. No new journal or replay format.
