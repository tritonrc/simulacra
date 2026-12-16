# S068 — A Cancelled Loop Starts No Tool Call

**Status:** Active
**Crates involved:** `simulacra-runtime`

## Dependencies

- **S012** — the `ToolRegistry` and tool dispatch
- The runtime cancellation token an embedder sets with `AgentLoop::set_cancellation_token`

## Why this spec exists

A loop with a cancellation token aborts the tool call in flight when the token is
signalled and answers it as cancelled. But dispatch spawns each call's task without looking
at the token. In a serial batch, every call after the one that was cancelled is still
spawned and only then aborted; in a parallel batch, every call is spawned whatever the
token says. A spawned task can be polled by another worker thread before the abort lands,
so a call's hooks and tool can start after the embedder has asked the loop to stop. A call
waiting for human approval when the token is signalled is answered as an approval denial,
not as cancelled, and the next call of the batch can still ask for approval.

An embedder that lets a person stop a running turn needs "stopped" to mean no further call
starts.

## Contract

**Admission.** A live call (not replayed) is admitted when its task, the first thing it
does once it runs, finds the token unsignalled. That check comes before the call's
`tool_call` hooks and its tool. A call that is not admitted runs neither and is answered as
a cancelled call. An admitted call is in flight: when the token is signalled it is aborted,
or awaited if its tool's metadata says it waits for runtime cancellation, exactly as today.

- The dispatcher also checks the token before spawning each call's task, serial or
  parallel, and does not spawn a call when it is signalled. Each call of a parallel batch is
  admitted on its own, so a signal between two spawns keeps every later call out.
- **Approval.** Before asking for approval, a call whose token is signalled is answered as
  cancelled and no approval is requested. A signal while a call waits for approval answers
  it as cancelled, not as a denial. A genuine denial is unchanged.
- **The cancelled answer** is today's: journal content `cancelled by user`, error status,
  marked cancelled, and `ERROR: cancelled by user` as the tool result message. A call that
  is not admitted is journalled and its tool-start activity emitted as now, so every tool
  call in the reply has a result. Its tool runs no `tool_invoke` span, since nothing is
  invoked.
- After a batch in which any call was cancelled, the step returns `ToolCallsProcessed` with
  one result per call, and the next step returns `Cancelled`, as today.
- A loop with no token, or whose token is never signalled, dispatches exactly as today.
  Replayed results are unchanged.

## Observability

No new signal. A call that is not admitted produces the same activity and journal entry as
a call aborted today, and no tool invocation span.

## Assertions

Each cancellation test establishes that the provider's reply reached dispatch (the token
is signalled after the reply is accepted, through a gate), asserts which dispatch mode ran,
and checks one correctly identified result per call and `Cancelled` on the next step. The
unsignalled controls establish normal continuation instead.

- [ ] Serial batch of two whose first tool blocks on a gate: signal while it is held; the
  first is answered cancelled, the second tool's invocation count and its before-hook count
  stay zero, and it is answered cancelled.
- [ ] Parallel batch (every tool advertises parallel support): a signal after the reply is
  accepted and before dispatch leaves every tool's invocation count at zero.
- [ ] Parallel batch: a signal from inside the first call's before-hook, while the other
  calls' tasks have not yet run their admission check, keeps each of them from invoking its
  hook or tool.
- [ ] Approval: a signal before the approval request emits no `ToolApprovalRequired`; a
  signal while waiting answers the call as cancelled (marked cancelled, not a denial) and
  the next call requests no approval; a genuine denial is still a denial.
- [ ] With no token, and with a token never signalled, both batch kinds invoke every tool
  once and return their results unchanged.
