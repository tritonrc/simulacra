# S067 — A Host May Amend a Registered Tool's Definition

**Status:** Active
**Crates involved:** `simulacra-tool`

## Dependencies

- **S012** — built-in tools and the `ToolRegistry` that holds them
- **S026** — the `tool_call` hooks that, with this spec, replace a host's wrapper

## Why this spec exists

A host sometimes needs the model to see a tool differently from how the
engine defines it: a field the host fills itself removed, a host-defined
argument added, a description that names the host's own options. Today the
only way is to wrap the tool and override `definition()`. With a
`tool_call` before-hook a host can already rewrite the arguments the model
sends into the ones the tool takes; what it cannot change is the schema the
model is shown.

## Contract

`ToolRegistry` gains:

```rust
pub fn amend_definition(
    &mut self,
    name: &str,
    amend: Arc<dyn Fn(&mut ToolDefinition) + Send + Sync>,
) -> Result<(), ToolError>;
```

- It applies to the registered tool whose definition is named `name`. With no
  such tool it returns `ToolError::ExecutionFailed("unknown tool: <name>")`
  and changes nothing.
- From then on every definition the registry hands out for that tool is the
  tool's own `definition()` with `amend` applied to it: `definitions`,
  `definitions_for`, `search_deferred`, `search_deferred_for`. The amendment
  is applied on each of those reads, so a tool whose own definition changes
  keeps changing underneath it. Both deferred searches match on the amended
  name and description.
- The amendment cannot rename the tool. If `amend` changes `name`, the name
  the registry hands out is still the tool's own. Finding a tool by name
  (calls, typed output, `metadata`, the duplicate check at registration)
  reads the tool's own name and never runs the amendment.
- A second `amend_definition` for the same tool replaces the first.
- The registry changes nothing else: the tool's exposure, its
  `advertised_to` filter, its metadata, how it is called, the arguments it
  receives and the hooks that run around it are as they were. Arguments that
  match the amended schema but not the tool's own reach the tool unchanged
  unless a `tool_call` before-hook rewrites them; the amendment does not
  translate anything. A host that advertises arguments its tool does not
  take must therefore also have a hook translate them before the tool parses
  them: for a tool the registry wraps, a `tool_call` before-hook on that
  registry's pipeline (`set_pipeline`). A tool that runs its own hooks
  (`handles_own_hooks`) parses some arguments before its hooks run, and the
  registry's pipeline never sees its calls, so not every argument of such a
  tool can be translated.

### Reach

The method amends a tool in a registry the host holds. Two things it does
not reach:

- A native child's `spawn_agent`. The engine registers it in the child's
  registry after the host's child registrar has run, so the host cannot name
  it from there. A host whose children may spawn and who needs the amendment
  there is out of scope.
- `/proc/tools`. Its files are a snapshot of `definitions()` (the directly
  exposed tools) taken when bootstrap populates the tool catalog; for a tool
  in that snapshot, an amendment made before that appears in it, one made
  after does not, and the snapshot does not follow later changes.

The registry does not catch a panic in `amend`: it reaches whoever asked for
the definitions, and the amendment stays installed.

This spec changes what the model is shown. Replacing a host's whole wrapper
also needs the wrapper's other jobs moved, such as awaited lookups and
writes around the call (S066 lets a `tool_call` hook await).

## Observability

No new signals.

## Assertions

- [ ] After `amend_definition`, `definitions()` returns the amended
  definition for that tool and the unamended definitions for every other.
- [ ] `definitions_for`, `search_deferred` and `search_deferred_for` return the
  amended definition for a tool exposed and advertised the matching way, and
  both deferred searches match a term that appears only in the amended
  description.
- [ ] `amend_definition` for a name no tool has returns `unknown tool: <name>`
  and leaves every definition unchanged.
- [ ] An amendment that changes `name` does not rename the tool: the
  definition keeps the tool's name, the tool is still called and found by
  that name, registering another tool under the original name is still
  refused as a duplicate, and a tool can be registered under the name the
  amendment tried to give.
- [ ] Calling the tool, converting its typed output, reading its `metadata`
  and registering another tool never run the amendment (a counting
  amendment stays at zero); each advertisement read runs it once.
- [ ] A second amendment replaces the first.
- [ ] The amendment is applied on every read: a tool whose own `definition()`
  changes between reads yields the amended form of the new definition.
- [ ] Calling the amended tool runs it with the arguments the model sent (no
  hook) or the arguments a `tool_call` before-hook produced (with one); the
  amendment alters neither.
- [ ] A tool's exposure, `advertised_to` filtering and `metadata` are the same
  before and after an amendment.
