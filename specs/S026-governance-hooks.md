# S026 — Governance Hook Pipeline

**Status:** Active
**Crate:** `simulacra-hooks` (new)

## Dependencies

- **S003** — QuickJS runtime (JS hook execution)
- **S010** — Observability conventions
- **S025** — WASM tool hosting (future: WASM hook runtime, same interface)

## Scope

Rack-style middleware pipeline for governance hooks. Hooks wrap agent operations — inspect, modify, or deny. JS runtime for S026; WASM and Rust built-in runtimes are additive (same `invoke` interface).

**In scope:**
- New `simulacra-hooks` crate — pipeline framework, verdict model, hook chaining
- `HookModule` trait — runtime-agnostic interface
- `HookPipeline` — ordered middleware chains per operation type
- JS hook runtime via QuickJS with timeout enforcement
- 4 operation types: `tool_call`, `llm`, `spawn`, `http_request`
- Each of those operations has before + after phases (onion model)
- The `stop` operation, asked before a reply ends an agent's run (before phase only)
- Verdicts: `Continue` (optionally modify), `Deny` (short-circuit), `Kill` (terminate agent)
- `[[hooks.*]]` config section
- Integration into `ToolRegistry`, agent loop, `SpawnAgentTool`, `UreqHttpClient`
- Sample JS hooks for testing
- Journal entries for denials and kills

**Out of scope:**
- WASM hook runtime (additive — same `HookModule` trait via `simulacra-wasm`)
- Rust built-in hooks (trivial — implement `HookModule` directly)
- Stateful hooks (sliding windows, counters, pattern detection over time)
- I/O hooks beyond HTTP (file, shell — future spec, same pipeline)
- Hook distribution / registry
- `on_budget_threshold` event hooks

## Context

Enterprise AI agents need governance that's enforced by the runtime, not trusted to the model. S026 implements a Rack-style middleware pipeline where hook modules wrap agent operations. Each hook can observe (log, meter), modify (redact PII, inject secrets), or decide (deny unauthorized actions, kill runaway agents).

Hooks are stateless — each invocation is independent. A single hook module handles one operation type. Multiple hooks on the same operation chain in config order (first-deny-wins). The pipeline drives the chain: before hooks run forward, the operation executes, after hooks run in reverse (onion model).

S026 ships with JS hooks via QuickJS. An admin writes a 20-line `.js` file, references it in `simulacra.toml`, done. WASM hooks (compiled, fuel-metered) use the same `invoke` interface and will be wired in a follow-up via the S025 infrastructure.

## Design

### Verdict model

```rust
pub enum Verdict {
    /// Proceed. Optionally replace the context JSON.
    Continue { modified_context: Option<String> },
    /// Block the operation. It does not execute.
    Deny { reason: String },
    /// Terminate the agent immediately.
    Kill { reason: String },
}

pub enum Phase {
    Before,
    After,
}

pub enum Operation {
    ToolCall,
    Llm,
    Spawn,
    HttpRequest,
    Stop,
}
```

### HookModule trait

```rust
/// Runtime-agnostic interface for hook execution.
/// Implemented by JsHookModule (S026), WasmHookModule (future), or Rust builtins.
pub trait HookModule: Send + Sync {
    fn name(&self) -> &str;
    fn invoke(
        &self,
        phase: Phase,
        operation: Operation,
        context: &str,
    ) -> Result<Verdict, HookError>;
}
```

### Pipeline execution

```rust
pub struct HookChain {
    hooks: Vec<Box<dyn HookModule>>,
}

pub struct HookPipeline {
    chains: HashMap<Operation, HookChain>,
}
```

`HookPipeline::wrap()` drives the onion:

1. Walk hooks forward (config order), calling `invoke(Before, op, ctx)` on each
2. If any returns `Deny` → stop, return error, operation does not execute
3. If any returns `Kill` → stop, return kill error, agent terminates
4. If `Continue` with modified context → pass modified context to next hook
5. Execute the operation with the (possibly modified) context
6. Walk hooks in reverse, calling `invoke(After, op, ctx_with_result)` on each
7. `Deny` in after-phase is ignored (operation already ran, logged as warning)
8. `Kill` in after-phase terminates the agent
9. `Continue` with modified context → pass modification to next hook
10. Return the (possibly modified) result

### Chaining semantics

- Hooks run in config order. First `Deny` or `Kill` stops the before-chain.
- After-hooks run in reverse config order (onion unwinding).
- Modifications chain — each hook sees the previous hook's output.
- Config order IS the priority. Security team puts their hook first.

### JS hook runtime

```rust
pub struct JsHookModule {
    name: String,
    script: String,
    timeout_ms: u64,
}
```

Each `invoke` call:
1. Create a fresh QuickJS runtime (no state between invocations)
2. Set interrupt callback with wall-clock deadline
3. Evaluate the module, call `invoke(phase, operation, context)`
4. Parse return value as verdict: `{ continue: null|string }`, `{ deny: string }`, `{ kill: string }`
5. If timeout fires → `HookError::Timeout` → the pipeline treats it as `Deny` (fail closed), or in a `stop` chain goes on to the next hook
6. Drop the runtime

**JS hook contract:**

```javascript
// hooks/example.js
export function invoke(phase, operation, context) {
    const ctx = JSON.parse(context);
    // observe, modify, or decide
    return { continue: null };
}
```

### Timeout/fuel enforcement

| Runtime | Limit mechanism | Default | Exceed behavior |
|---------|----------------|---------|-----------------|
| JS | Wall-clock timeout (interrupt callback) | 100ms | Deny (fail closed) |
| WASM (future) | Fuel metering | 100,000 | Deny (fail closed) |
| Rust built-in (future) | None | N/A | Trusted |

Configurable per-hook in `simulacra.toml`. A `stop` chain does not deny on a timeout: see `stop` under Context schemas.

### Context schemas

Each operation type passes a JSON context. Content varies by phase:

**`tool_call`:**
- Before: `{"tool": "shell_exec", "arguments": {"command": "git push"}}`
- After, when the tool succeeded: `{"tool": "shell_exec", "arguments": {"command": "git push"}, "result": "..."}`
- After, when the tool failed: `{"tool": "shell_exec", "arguments": {"command": "git push"}, "error": {"kind": "execution_failed", "detail": "..."}}`

`error` is the `ToolError` the caller would receive. `kind` is `invalid_arguments`,
`execution_failed` or `capability_denied`. `detail` is the message, or
`{"operation": "...", "reason": "..."}` for `capability_denied`.

**`llm`:**
- Before: `{"model": "claude-sonnet-4-6", "message_count": 12}`
- After: `{"agent_id": "researcher-1", "request_complete": true, "request_provider": "anthropic", "request_model": "claude-sonnet-4-6", "model": "claude-sonnet-4-6", "content": "...", "tool_calls": [...], "finish_reason": "end_turn", "usage": {"input_tokens": 100, "output_tokens": 50, "cache_read_input_tokens": 0, "cache_write_input_tokens": 0}}`

A modified `Continue` context may supply a one-request `request_hint` before
the call or `deny_tool_calls` by ID and reason after it, as specified in
[S072](S072-llm-hook-feedback.md). The loop adds no prompt messages to the
hook input. The hint is excluded from the message count and the history
comparison. A denied tool call returns a tool error before execution.
An after-phase `Deny` still only warns.

`request_complete` ([S071](S071-request-completeness.md)) is true only
when the loop passed its complete pre-compaction message sequence to a live
provider for this reply. A replaced observation, a dropped message and a
replayed reply all yield false. This compares the structured messages at
the provider boundary. A hook cannot infer how the provider handled them
or what was available on another step.

`request_provider` ([S080](S080-embedded-child-profiles.md)) identifies
the provider selected for a live call. It comes from the provider's
profile. The field is absent on replay and for unprofiled providers,
including the legacy `OpenAiProvider::new` client. Hooks cannot infer
the provider from a model name shared by multiple providers.

`agent_id` is the id of the loop that made the call, so one hook shared by a parent and its
children can tell whose reply it saw. `request_model` is the model the loop was configured
with, the same name the before context carries as `model`. The after context's `model` is the
reply's own (`ProviderResponse.model`), whatever the provider adapter set: it need not equal
the configured name (a provider may report a dated snapshot for an alias, or a gateway its
routed model) and may be empty. A hook that needs the configured name reads `request_model`.
`finish_reason` is the provider's, as the loop keeps it:
a reply cut off under `max_tokens` shows that reason and none of the tool calls the loop
dropped. A reason the loop knows is a string (`"end_turn"`, `"tool_use"`, `"max_tokens"`,
`"stop_sequence"`, `"refusal"`); any other is `{"other": "<the provider's value>"}`, as the
adapter sanitized it (`"missing"` when the reply carried none). `usage`
carries the reply's four token counts.

The after hooks also run for a reply the loop received and then discards because the turn was
cancelled while that reply was arriving. The chain runs exactly as it does for a kept reply,
with the same consequences for the turn. When it lets the turn go on, the turn ends cancelled
and keeps nothing of the reply's final message (text its stream already forwarded stays
forwarded). No after hook runs when the provider call handed the loop no reply to act on: a
cancellation that won before the call returned, or a kill already pending when it returned.

**`spawn`:**
- Before: `{"agent_type": "researcher", "system_prompt": "...", "budget": {...}}`
- After: `{"agent_type": "researcher", "result": "...", "tokens_used": 1234}`

**`http_request`:**
- Before: `{"url": "https://api.github.com/...", "method": "GET", "headers": {...}, "body": null}`
- After: `{"url": "https://api.github.com/...", "method": "GET", "status": 200, "headers": {...}, "body": "..."}`

**`stop`:**
- Before: `{"agent_id": "researcher-1", "content": "...", "finish_reason": "end_turn", "denials": 0}`

The loop runs the `stop` chain when a reply it keeps carries no tool call: the reply that ends
the agent's run. `content` is that reply's text and `finish_reason` its finish reason, written
as in the `llm` after context. `denials` is how many of this loop's stops the chain has denied
since the last one it let through, so a hook that keeps no state can tell a first stop from a
repeated one.

`stop` has a before phase only.

- `Continue` lets the run end as it would with no hook. A changed context reaches the hooks
  after it and changes nothing else.
- `Deny(reason)` keeps the agent going. The loop appends the reason to the conversation as a
  user message, exactly as the hook wrote it, and the run goes on: `run` takes its next turn,
  and `run_single_turn` returns `TurnResult::StopDenied` with the reply and the reason. The
  denied reply stays in the conversation, and the turn and tokens it used stay spent, so the
  budget and `max_turns` bound a chain that never lets go. The context strategy treats the
  reply and the reason as it treats any other message.
- `Kill(reason)` ends the run as a kill does for any operation.
- A `stop` hook that times out does not hold the agent: the chain goes on to its next hook as
  if that one had returned `Continue`, and the timeout is counted and logged as a warning.
  Every other before-hook timeout denies its operation; denying here would buy more model
  calls on the word of a hook that could not answer.

The chain does not run when the turn produced no reply to end on (budget exhausted before the
call, or a cancelled turn, one whose reply the provider had already delivered included).

A spawn-policy kill that arrives while the chain runs outranks the chain's answer, whatever
it was: the run ends as that kill, and the chain's verdict is neither journaled nor applied.

On replay the record decides, as it does for a tool call's result: while recorded entries
remain, the loop does not ask the chain. A recorded `stop` denial is denied again with the
recorded hook name and reason, a recorded `stop` kill ends the run as that kill, and any other
next entry means the stop was let through. A child that settled while the chain ran left its
`SubAgentCompleted` entry before the verdict, and the loop reads past it. So a recorded stop is
decided the same whatever `stop` hooks the replaying loop has, or with none. A stop that was
let through leaves no entry, so where the record ends on a reply the loop asks the chain, and
`denials` counts the denials the record held. A recorded spawn-policy kill is not replayed,
here or at any other point of a turn: the loop reads spawn kills from the live signal and from
the journal it writes, never from the record.

### Config

```toml
[[hooks.tool_call]]
name = "secret-injector"
runtime = "js"
module = "hooks/inject-secrets.js"
timeout_ms = 50

[[hooks.tool_call]]
name = "pii-scanner"
runtime = "js"
module = "hooks/scan-pii.js"
timeout_ms = 200

[[hooks.llm]]
name = "prompt-guard"
runtime = "js"
module = "hooks/prompt-guard.js"
timeout_ms = 100

[[hooks.http_request]]
name = "url-policy"
runtime = "js"
module = "hooks/url-policy.js"
timeout_ms = 50

[[hooks.stop]]
name = "tests-pass"
runtime = "js"
module = "hooks/tests-pass.js"
timeout_ms = 100
```

Config types:

```rust
pub struct HooksConfig {
    pub tool_call: Vec<HookEntry>,
    pub llm: Vec<HookEntry>,
    pub spawn: Vec<HookEntry>,
    pub http_request: Vec<HookEntry>,
    pub stop: Vec<HookEntry>,
}

pub struct HookEntry {
    pub name: String,
    pub runtime: String,       // "js" for S026
    pub module: String,        // path to .js file
    pub timeout_ms: Option<u64>,  // default 100
}
```

### Integration points

**`tool_call`** — `ToolRegistry::call()` in `simulacra-tool`. Pipeline wraps the tool invocation.

**`llm`** — agent loop in `simulacra-runtime`. Pipeline wraps the `provider.chat()` call.

**`spawn`** — `SpawnAgentTool::call()` in `simulacra-runtime`. Pipeline wraps child creation + execution.

**`http_request`** — `UreqHttpClient::request()` in `simulacra-http`. Pipeline wraps the outbound HTTP call.

**`stop`** — agent loop in `simulacra-runtime`. The before-chain runs after a reply with no tool call is journaled and before the turn reports the run complete.

`HookPipeline` is `Arc<HookPipeline>`, created at bootstrap, passed to all integration points.

**`Kill` handling:** When a hook returns `Kill`, `HookError::Killed` propagates up. The agent loop catches it and terminates with `exit_reason: "PolicyKill"`. A `JournalEntryKind::HookKill` entry is recorded.

### Crate position

```
simulacra-types (leaf)
  ├→ simulacra-hooks (pipeline, verdict, HookModule trait — no runtime deps)
  ├→ simulacra-quickjs (existing — JS execution)
  └→ ...
       └→ simulacra-cli (creates JsHookModules, builds HookPipeline, passes to agent loop)
```

`simulacra-hooks` depends only on `simulacra-types` (for journal types). It does NOT depend on `simulacra-quickjs` — the JS runtime is wired by the CLI, not by the hooks crate. This keeps the framework runtime-agnostic.

## Behavior

### Pipeline execution

1. `HookPipeline::wrap()` runs the before-chain in config order.
2. If a before-hook returns `Deny`, the operation does not execute. `run_before_attributed` returns the `Deny` verdict and the name of the hook that gave it.
3. If a before-hook returns `Kill`, the operation does not execute. `HookError::Killed` is returned.
4. If a before-hook returns `Continue` with modified context, the modified context is passed to the next hook and to the operation.
5. After all before-hooks pass, the operation executes.
6. After-hooks run in reverse config order.
7. If an after-hook returns `Deny`, it is logged as a warning and treated as `Continue` (operation already ran).
8. If an after-hook returns `Kill`, `HookError::Killed` is returned.
9. If an after-hook returns `Continue` with modified context, the modification is passed to the next after-hook and returned as the result.
10. The pipeline returns the final (possibly modified) result.

### JS hook execution

11. Each `invoke` call creates a fresh QuickJS runtime, separate from the agent's sandbox QuickJS. No state persists between invocations. Hook JS execution is isolated from agent JS execution.
12. The JS module is evaluated and its `invoke` function is called with `(phase, operation, context)`.
13. The return value is parsed as a verdict object with one key: `continue`, `deny`, or `kill`.
14. `{ continue: null }` → `Verdict::Continue { modified_context: None }`.
15. `{ continue: "json string" }` → `Verdict::Continue { modified_context: Some(json) }`.
16. `{ deny: "reason" }` → `Verdict::Deny { reason }`.
17. `{ kill: "reason" }` → `Verdict::Kill { reason }`.
18. Invalid return value → `HookError::ExecutionError`.

### Timeout enforcement

19. Before calling JS `invoke`, a wall-clock deadline is set.
20. QuickJS interrupt callback checks the deadline periodically.
21. If the deadline passes, JS execution is terminated.
22. A before-hook timeout is treated as `Deny` with reason `"hook timeout after {timeout_ms}ms (fail closed)"`. Fail closed. A `stop` hook is the exception: the chain goes on to its next hook as if the timed-out one had returned `Continue`.
23. Default timeout is 100ms if not configured.

### Integration

24. `ToolRegistry::call()` wraps tool invocations through the pipeline's `tool_call` chain.
    A call the tool failed runs the after-chain too, with `error` in place of `result` and the
    arguments the tool was called with. The caller receives the `error` the chain returns, so a
    hook may amend a failure, its kind included. A hook cannot turn a failure into a success:
    when the returned context has no `error` that reads as a `ToolError`, the tool's own failure
    stands. The failure context is always `{"tool", "arguments", "error"}`, whatever payloads the
    tool defines for its other hook contexts. A call a before-hook denied, a call to an unknown
    tool, and a tool that owns its hooks run no generic after-chain.

    A call a before-hook denied fails with `ToolError::ExecutionFailed` whose message is the
    denial reason with nothing added: the hook's reason as the hook wrote it, or the pipeline's
    timeout text for a hook that timed out. The model reads that message inside the error's own
    `execution failed: ` framing, so its wording belongs to the hook's author. The registry logs
    the denial once, at ERROR, as `hook denied tool call` with the tool's name, the hook's name
    and the error, so a denial can be told from a tool's own failure without reading the message.

    When a chain returns the context it was given, the arguments reach the tool and the result
    or error reaches the caller as they were, with no round trip through the context text.
25. Agent loop wraps `provider.chat()` through the pipeline's `llm` chain. The after-context
    names the loop's agent, the reply's finish reason and all four token counts, so a hook can
    account for a reply without reaching into the loop.
26. `SpawnAgentTool::call()` wraps spawn through the pipeline's `spawn` chain.
27. `UreqHttpClient::request()` wraps HTTP through the pipeline's `http_request` chain.
28. `HookPipeline` is `Arc<HookPipeline>`, created at bootstrap.
28a. The agent loop runs the `stop` before-chain when a reply it keeps carries no tool call. A
    denial appends its reason to the conversation as a user message and the run goes on; the
    context's `denials` counts the stops denied since the last one let through.
29. `Kill` verdict propagates as `HookError::Killed`. Agent loop terminates with `exit_reason: "PolicyKill"`.

### Journal

30. `Deny` verdicts produce a `JournalEntryKind::HookDenial` entry with hook name, operation, and reason.
31. `Kill` verdicts produce a `JournalEntryKind::HookKill` entry with hook name, operation, and reason.

### Config

32. `[[hooks.tool_call]]`, `[[hooks.llm]]`, `[[hooks.spawn]]`, `[[hooks.http_request]]`, `[[hooks.stop]]` sections in `simulacra.toml`.
33. Each entry has `name`, `runtime`, `module`, and optional `timeout_ms`.
34. `runtime = "js"` is the only supported runtime in S026.
35. Hooks run in config order within each operation type.
36. Missing `[[hooks.*]]` sections means no hooks — operations run unmediated.

## Assertions

### Pipeline

- [x] Before-hooks run in config order.
- [x] After-hooks run in reverse config order (onion unwinding).
- [x] `Deny` in before-phase prevents the operation from executing.
- [x] `Kill` in before-phase prevents the operation and returns killed error.
- [x] `Deny` in after-phase is logged as warning and treated as `Continue`.
- [x] `Kill` in after-phase returns killed error.
- [x] `Continue` with modified context passes modification to next hook.
- [x] Modifications chain — each hook sees previous hook's output.
- [x] First-deny-wins — remaining before-hooks are not called after a deny.
- [x] Empty hook chain (no hooks configured) passes through unchanged.

### JS runtime

- [x] JS hook `invoke(phase, operation, context)` is called with correct arguments.
- [x] `{ continue: null }` returns `Verdict::Continue` with no modification.
- [x] `{ continue: "json" }` returns `Verdict::Continue` with modified context.
- [x] `{ deny: "reason" }` returns `Verdict::Deny` with reason.
- [x] `{ kill: "reason" }` returns `Verdict::Kill` with reason.
- [x] Invalid return value returns `HookError::ExecutionError`.
- [x] Each invocation uses a fresh runtime — no state between calls.
- [x] Timeout exceeded → treated as `Deny` (fail closed), except in a `stop` chain.
- [x] Default timeout is 100ms.

### Integration

- [x] `ToolRegistry::call()` runs `tool_call` hook chain around tool invocations.
- [x] Agent loop runs `llm` hook chain around `provider.chat()`.
- [x] The `llm` after-context carries the loop's agent id, the reply's finish reason and its four token counts.
- [x] A reply cut off under `max_tokens` whose tool calls the loop dropped reaches the after-hook with that finish reason and no tool calls.
- [x] `SpawnAgentTool::call()` runs `spawn` hook chain around child agent execution.
- [x] `UreqHttpClient::request()` runs `http_request` hook chain around outbound HTTP.
- [x] `Kill` verdict propagates to agent loop and terminates with `exit_reason: "PolicyKill"`.
- [x] Denied tool calls return `ToolError::ExecutionFailed` whose message is the denial reason, with nothing added.
- [x] A failed tool call runs the `tool_call` after-chain with `{"tool", "arguments", "error"}`, for each `ToolError` kind, and carries the arguments a before-hook rewrote.
- [x] A failed tool call no after-hook changed returns the tool's own `ToolError`, kind and text unchanged.
- [x] An after-hook that returns a changed `error` changes the `ToolError` the caller receives.
- [x] An after-hook that removes `error`, adds a `result`, or returns an `error` that is not a `ToolError` leaves the tool's own failure in place.
- [x] `Kill` in the after-phase of a failed tool call returns the same hook error as on a successful one.
- [x] A failed call to a tool that owns its hooks runs no generic after-chain.
- [x] A call a before-hook denied runs no after-chain.
- [x] A failed call to a tool that defines its own hook payloads still runs the after-chain with `{"tool", "arguments", "error"}`.
- [x] An after-hook may change the kind of a failure.
- [x] An after-hook that returns text that is not JSON leaves the tool's own failure in place.
- [x] A call whose chain returns the context unchanged passes the arguments to the tool and the result to the caller exactly as they were, including a number that does not survive a round trip through JSON text.

### Stop

- [x] A reply with no tool call runs the `stop` before-chain with `{"agent_id", "content", "finish_reason", "denials"}`, and a reply with a tool call does not.
- [x] With every `stop` hook returning `Continue`, the turn completes as it does with no hook, a changed context included.
- [x] A denied stop appends the reason as a user message after the reply, exactly as the hook wrote it, and `run_single_turn` returns `TurnResult::StopDenied` with that reply and reason.
- [x] `run` goes on after a denied stop: the next request carries the reply and the reason, and the run ends on the first stop the chain lets through, with both replies' token usage counted.
- [x] `denials` is 0 on a loop's first stop, counts each denial since the last stop let through, and is 0 again on the stop after one let through.
- [x] A run whose every stop is denied ends at `max_turns` with `ExitReason::MaxTurns`.
- [x] `Kill` from a `stop` hook ends the run with `ExitReason::PolicyKill` naming the hook.
- [x] A `stop` hook that times out lets the stop go ahead, and a later hook in the chain still runs and may deny.
- [x] A hook on another operation that times out in the before phase still denies.
- [x] The chain does not run for a turn that ends budget-exhausted or cancelled, a cancelled turn whose reply the provider had already delivered included.
- [x] A spawn-policy kill that arrives while the `stop` chain runs ends the run with `ExitReason::PolicyKill` naming the spawn hook, whether the chain let the stop through, denied it or killed, and no `stop` verdict is journaled.
- [x] A replayed run denies a recorded denied stop again and follows its record to the end without asking the chain, with a hook that would let the stop through and with no hooks at all.
- [x] A replayed run ends on a recorded `stop` kill with `ExitReason::PolicyKill` naming the recorded hook.
- [x] A replayed run finds a recorded `stop` denial or kill behind the `SubAgentCompleted` entry of a child that settled while the chain ran.
- [x] A replayed run whose record ends on a reply asks the chain about that stop, and one whose record ends on a denial asks it about the next with `denials` counting the recorded denial.

### Config

- [x] `[[hooks.tool_call]]` section is parsed into hook entries.
- [x] `[[hooks.llm]]` section is parsed into hook entries.
- [x] `[[hooks.spawn]]` section is parsed into hook entries.
- [x] `[[hooks.http_request]]` section is parsed into hook entries.
- [x] `[[hooks.stop]]` section is parsed into hook entries, and a hook named there is in the bootstrapped pipeline's `stop` chain.
- [x] Missing hook sections mean no hooks (operations run unmediated).
- [x] Invalid runtime value returns a config error.

### Journal

- [x] `Deny` verdict produces a `HookDenial` journal entry with hook name, operation, reason.
- [x] `Kill` verdict produces a `HookKill` journal entry with hook name, operation, reason.
- [x] A denied stop produces a `HookDenial` entry and a killed one a `HookKill` entry, each with the hook's name, operation `stop` and the reason.

## Observability (see S010)

- [x] `simulacra_hook_invoke` span per hook invocation with `simulacra.hook.name`, `simulacra.hook.operation`, `simulacra.hook.phase`, `simulacra.hook.verdict`.
- [x] `simulacra.hooks.invocations` counter with `hook`, `operation`, `phase`, `verdict` labels.
- [x] `simulacra.hooks.denials` counter with `hook`, `operation` labels.
- [x] `simulacra.hooks.timeouts` counter with `hook`, `operation` labels.
- [x] `tracing::info!` on deny or kill with reason.
- [x] `tracing::warn!` on timeout (treated as deny, or in a `stop` chain passed over).
- [x] A denied tool call logs one ERROR event `hook denied tool call` with `gen_ai.tool.name`, `simulacra.hook.name` and `error`, and no `tool error` event.
- [x] `tracing::debug!` on each hook invocation.
- [x] A denied stop logs one INFO event `hook denied stop` with `simulacra.agent.id`, `simulacra.hook.name` and `reason`.
