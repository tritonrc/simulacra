# S085 — Report an output cutoff as an incomplete run

Crate: simulacra-runtime. Extends S009, S080 and S083.

A provider can run out of output tokens in the middle of a tool call.
The provider drops the unfinished call. A caller that runs the entire
loop, including the parent of a native child, must not mistake that for
a successful answer. A per-request cutoff can occur with a large run
balance still available.

## Acceptance

- [ ] Keep the existing AgentLoop::run convention for clients that
  interpret the end of a turn as completion of a run. Offer
  set_fail_on_output_cutoff(bool) for callers that require a finished
  answer. It defaults to false. Use it automatically for native children
  selected through ProviderKind::Configured. Existing built-in provider
  selection keeps its current behavior.
- [ ] When a terminal turn has FinishReason::MaxTokens and the check
  is enabled, AgentLoop::run
  returns an AgentLoopOutput with ExitReason::Error and a fixed safe
  message mentioning the output limit. Preserve the message and usage,
  including cached input. The supervisor sees a failed child. Do not
  charge twice, retry, dispatch an unfinished tool or add an exit variant.
- [ ] Use the recorded finish reason on replay. Verify that a live call
  and its journal replay agree, with no new model or tool call on replay.
  Single-step clients still see the original MaxTokens finish reason.
  Keep normal completion, refusal, cancellation, hooks and overall budget
  exhaustion distinct. No change to ACP, workspace placement or provider
  selection.

Retain the S009 completion log and run span. Confirm the non-success exit
and token totals are observable without including any provider content,
tool arguments or credentials in the new diagnostic.
