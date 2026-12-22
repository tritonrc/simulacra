# S071 — Report request completeness to model after-hooks

**Status** Active. **Crates** `simulacra-runtime`, `simulacra-types`.

An after-hook may need to know whether a proposed action relied on a
complete history. The journal contains full tool replies. The model can
receive a shortened result in the same position with the same ID. A count
of messages cannot distinguish the two.

Extend the S026 LLM after-hook with one boolean, `request_complete`. It
compares the history the loop offered for compaction with the messages
the loop passed to the provider on that step. This is a statement about
the provider boundary. It says nothing about the provider's internal
handling of those messages or events before this run's history began.

## Acceptance

- [ ] For an unchanged live request, the after-hook receives
  `request_complete: true`. Exercise both streaming and ordinary replies.
  The flag describes this step alone, including on a streamed reply that
  the loop discards after cancellation.
- [ ] Return false when a message was removed, reordered or changed, even
  by a strategy preserving the message count and string length. Compare
  ordered structured messages including roles, text, tool call IDs, names
  and arguments, reply IDs and provider-native blocks. A replaced tool
  observation must be detectable without examining a marker string.
- [ ] Exercise actual token pressure across calls. An observation that
  fits the initial window can be shortened after usage reduces the
  remaining budget. Check the changed provider input and false flag on
  that step, and the original input and true flag with enough remaining
  budget.
- [ ] A replayed reply that skipped the provider reports false. The loop
  cannot certify the historical request from a recorded response. A response
  from a new live call after the replay prefix uses its own comparison.
- [ ] The flag is available before the returned tools execute. Exercise
  an actual hook that kills an action on loss of context. It must see
  the existing call data, prevent tool execution and produce the normal
  attributed hook-kill journal entry. The flag adds no request bodies,
  file names, tool observations, or opaque message blocks to hook JSON.

Keep the change additive. Do not change compaction, the provider, storage
schema, replay inputs, built-in verdicts, hook ordering, token metering or
telemetry. Use a borrowed comparison. Avoid cloning or serializing the
prompt to decide equality. Update the S026 description of this payload.
