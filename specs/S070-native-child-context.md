# S070 — Native child context follows the token budget

**Status:** Active
**Crate:** `simulacra-runtime`

A native child can ask for a set of small files in a single turn. With a
fixed window of five results, a sixth reply can hide the first before the
child has seen it even once. A later tool call can hide a different result
between the decision and the final reply. Neither loss appears in the full
journal.

Use the existing `simulacra-context` sliding window for the native child
built by the spawn factory. The window is already sized by the agent loop
from its model context and remaining token budget. Callers explicitly
choosing observation masking keep its existing behavior. Leave the root
loop, ACP runtime, tool grants, accounting, telemetry and journal format
alone. Budget pressure can still shorten context. Hosts that need a result
to support a decision must account for that case.

## Acceptance

- [ ] Through a real native spawn, a provider that requests at least seven
  small, distinguishable tool results together sees each original reply
  matched to its call in its very next request, including the first one.
  A later tool exchange leaves all those replies intact if they still fit.
- [ ] The same property holds when a native child makes more than five
  small requests across consecutive turns. The provider sees the task and
  earlier results through the final request. The completed run retains
  the original tool replies.
- [ ] Under a constrained token budget the native child still compacts.
  For a fixture with large old results and a small recent one, verify the
  actual provider input is bounded, retains the task and recent result,
  and contains no tool reply without its call. The completed run still
  has the original replies. Existing child budgets remain in force.

Use a deterministic provider with the real child factory and registry.
Observe provider requests independently of the returned transcript. A
test that looks only at that transcript misses this regression.
