# S066 — A Rust Hook May Await on a Tool Call

**Status:** Active
**Crates involved:** `simulacra-hooks`, `simulacra-tool`

## Dependencies

- **S026** — the hook pipeline, verdicts, phases and chaining this spec extends

## Why this spec exists

A `HookModule` answers synchronously. That fits a JS hook and any check made
from the context alone, but not a host's Rust hook that has to read or write
something before it can answer: look up the row a tool argument names, or
record what a call produced. A host that needs that today has to wrap the
tool itself, which is the pattern hooks exist to replace.

The tool call is already an `await` point: `ToolRegistry` runs the tool's
future between its before and after chains. Letting a hook await there costs
the engine nothing elsewhere.

## Contract

### The trait

`HookModule` gains one provided method:

```rust
fn invoke_async<'a>(
    &'a self,
    phase: Phase,
    operation: Operation,
    context: &'a str,
) -> Pin<Box<dyn Future<Output = Result<Verdict, HookError>> + Send + 'a>>;
```

Its default calls `invoke` with the same arguments and returns the result as
a ready future. A hook that needs to await overrides it. `invoke` stays
required. Existing hooks, the JS hook among them, do not change.

### The pipeline

`HookPipeline` gains `run_before_async_attributed` and `run_after_async`.
Each runs exactly as its synchronous counterpart (`run_before_attributed`,
`run_after`) does, with one difference: it awaits `invoke_async` for each hook
where the counterpart calls `invoke`. The two forms share the per-verdict
handling (what each verdict and error does to the chain, the counters, the
warnings) and differ only in how they obtain each hook's answer; neither
blocks on the other. As today:

- Before: hooks run in order, each seeing the previous hook's context. A
  `Deny` ends the chain and is returned with the denying hook's name. A
  `HookError::Timeout` is a denial ("hook timeout after {ms}ms (fail
  closed)"), except on `stop`, where it is passed over. `Kill` ends the chain
  as `HookError::Killed`.
- After: hooks run in reverse. A `Deny` and a `HookError::Timeout` are each
  warned and passed over, and later hooks still run with the context so far.
  `Kill` ends the chain as `HookError::Killed`.

What `ToolRegistry` makes of those outcomes (a denial or a kill becomes
`ToolError::ExecutionFailed`) does not change. S026's statement that a hook
kill ends the agent as `PolicyKill` with its own journal entry does not hold
on the `ToolRegistry` path today; this spec neither relies on it nor fixes
it.

The pipeline puts no deadline of its own on a hook. A hook that awaits bounds
its own wait, and when it gives up it returns `HookError::Timeout`.

If the future running a chain is dropped while a hook is awaiting, that
hook's future is dropped with it and no later hook in the chain runs. That
includes an after-hook. Whether such a drop happens depends on how the
runtime cancels the call (a cancelled turn aborts some tool tasks and awaits
others), and whether a write the hook had already submitted lands depends on
the backend. The engine guarantees only the drop.

### Where it is used

`ToolRegistry`'s call path (`call_raw`) runs the `tool_call` chains through
the async forms, before and after the tool. Live calls, approved calls and
calls at the replay frontier all reach it, serial calls through
`execute_one` and eligible parallel batches through
`execute_parallel_batch`, both via `call_output`; a recorded result that is
replayed runs no tool and no hook, as today. `call_raw` runs hooks only when
its registry has a pipeline (`set_pipeline`); a host that wants an awaiting
hook on a tool installs the pipeline on every registry that tool is
registered in. (The memory tools below are not governed by this: they take
their pipeline through `MemoryToolHandles`, as today.)

Everything else keeps the synchronous forms, and a hook there is invoked
through `invoke` whether or not it overrides `invoke_async`:

- The memory search and read-chunk tools, which run their own `tool_call`
  chains (`handles_own_hooks`). Their chains run inside an entered span and
  between a version check and a fetch; a suspension point in either place
  would leak the span to other tasks and let a write land between the check
  and the fetch.
- The `llm`, `spawn`, `stop`, `http_request` and `vfs_write` operations.

A hook that overrides `invoke_async` must therefore also answer through
`invoke`, at least for the tools and operations it is added to that do not
await.

### What does not change

For a pipeline whose hooks do not override `invoke_async`, a tool call
produces the same verdicts, contexts, arguments, results, errors, journal
entries, counters and log lines as before.

## Observability

No new signals. A hook invoked through `invoke_async` counts in
`simulacra.hooks.invocations`, `simulacra.hooks.denials` and
`simulacra.hooks.timeouts` with the same `hook`, `phase` and `operation`
labels as one invoked through `invoke`.

## Assertions

- [ ] A hook that does not override `invoke_async` returns, through
  `invoke_async`, exactly what `invoke` returns for the same input, and
  `invoke` is called once.
- [ ] Through `ToolRegistry`, a before-hook on `tool_call` whose
  `invoke_async` awaits (yields at least once) before returning
  `Continue(Some(..))` has its modified arguments reach the tool.
- [ ] Through `ToolRegistry`, a before-hook on `tool_call` whose
  `invoke_async` awaits before returning `Deny(reason)` stops the call: the
  tool does not run and the caller gets `ExecutionFailed(reason)`.
- [ ] Through `ToolRegistry`, an after-hook on `tool_call` whose
  `invoke_async` awaits before returning a modified context amends a
  successful result.
- [ ] Through `ToolRegistry`, an after-hook on `tool_call` whose
  `invoke_async` awaits before returning a modified context amends a failed
  call's error the way a synchronous after-hook can.
- [ ] An awaiting before-hook that returns `HookError::Timeout` fails the
  call closed with the text "hook timeout after {ms}ms (fail closed)". The
  denial is attributed to the hook's `name()` and counts once in
  `simulacra.hooks.denials` under it; the timeout counts once in
  `simulacra.hooks.timeouts` under the `hook` string carried by the
  `HookError::Timeout`. A test gives the two different values.
- [ ] An awaiting after-hook that returns `Deny` or `HookError::Timeout` is
  passed over: later after-hooks still run, and the result carries the
  context accumulated so far.
- [ ] An awaiting hook that returns `Kill`, before or after the tool, fails the
  call with `ExecutionFailed`, as a synchronous hook's kill does; a before
  kill never runs the tool.
- [ ] Chains mixing synchronous and awaiting hooks run in order, before
  forward and after in reverse, each hook seeing the previous hook's context.
- [ ] An awaiting hook counts once in `simulacra.hooks.invocations` with the
  right `hook`, `phase` and `operation` labels, and a before denial once in
  `simulacra.hooks.denials`.
- [ ] Dropping the call's future while a before-hook is awaiting drops that
  hook's future, runs no later hook and never runs the tool; dropping it
  while an after-hook is awaiting drops that hook's future and runs no later
  after-hook.
- [ ] The memory search and read-chunk tools invoke a hook that overrides
  `invoke_async` through `invoke`.
- [ ] A hook that overrides `invoke_async` and is added to `llm`, `spawn`,
  `stop`, `http_request` or `vfs_write` is invoked through `invoke` there.
- [ ] With only synchronous hooks, existing `ToolRegistry`, memory tool and
  pipeline tests pass unchanged.
