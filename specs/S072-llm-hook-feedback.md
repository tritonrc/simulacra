# S072 — Request hints and tool call denials from LLM hooks

**Status** Active. **Crates** `simulacra-hooks`, `simulacra-runtime`.

An embedder can guide the next provider request and review the proposed
calls together before any of them runs. Use the existing S026 `llm`
hooks. A hook returns `Continue(Some(json))` with a modified context
containing an optional field for its phase. For example, a before-hook
can add `"request_hint": "Check the current revision before writing."`
and an after-hook can add
`"deny_tool_calls": [{"id":"c2","reason":"Read the current revision first."}]`.

Only these fields affect the loop. Other context edits still chain under
S026. No edit can replace messages, change the model, alter the reply or
create, remove, reorder or rewrite tool calls. The existing verdicts keep
their meaning, including the warning for an after-phase `Deny`. Keep the
existing hook inputs, provider interface, journal schema and telemetry.

## Acceptance

- [ ] The final before context supplies at most one `request_hint` string
  of up to 1024 UTF-8 bytes. A later hook can revise or remove it. Absence
  or blank text adds nothing. For both ordinary and streaming live calls,
  add a nonblank hint to the end of the compacted request, where S074 has
  the provider send it in a form its model accepts. It guides one request.
  Keep it out of the transcript, journal, log output and next turn.
  No prompt messages enter hook input.
- [ ] The request journal and before-hook message count still describe
  the compacted history. The S071 `request_complete` comparison excludes
  the added hint alone. Unchanged live history reports true, an edited
  or shortened history reports false and replay reports false. The
  after-hook sees the existing full batch after finish-reason filtering.
- [ ] Collect `deny_tool_calls` arrays in after-hook execution order.
  Each entry names an original call by its exact string `id` and supplies
  a nonblank string `reason` of at most 1024 UTF-8 bytes. The first
  denial for each ID stands with the name of the hook that issued it.
  A later hook may deny other calls and cannot retract or replace an
  earlier denial. Take attribution from the pipeline. Never dispatch
  from hook JSON.
- [ ] A malformed reserved field fails with a hook error before the
  affected operation. An invalid hint prevents the provider call. For a
  kept live batch, validate every denial before starting any call, even
  when all tools support parallel execution. Reject unknown or ambiguous
  IDs. Keep the reply and usage journaled and metered. Diagnostics must
  not echo the offending payload. Unrelated edits retain S026 behavior.
- [ ] For a denied call, skip approval, tool hooks and execution. Record
  the ordinary `ToolCall`, an attributed `HookDenial` for `tool_call` with
  the exact reason, and an error `ToolResult`. Preserve the assistant
  message and return one tool reply per original ID in order. The model
  sees `ERROR: execution failed: <reason>` and may retry, even if every
  call was denied. Allowed siblings still run through ordinary approval,
  capability, cancellation and tool checks. Count the reply and its
  usage once. Keep existing activity redaction.
- [ ] Recorded tool results win on replay with different hooks or none.
  A recorded denial yields the same error without executing the call.
  Consume the recorded batch through the next turn without divergence.
  Apply current decisions to calls needing live execution at the replay
  frontier. A replayed reply does not send a hint to a provider.
