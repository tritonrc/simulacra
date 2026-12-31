# S104 — Preserve a cache boundary across an omitted assistant reply

Scope is `simulacra-provider`. Extends S076 and S103. A host can
continue after a successful response without text or tool calls. Such
an assistant message contributes no input item to the next Responses
request. It must not hide the last eligible text from a host boundary.

## Acceptance

- [ ] On an S103 direct OpenAI model, apply the host boundary to the
  immediately preceding **encoded item**. The same request with zero,
  one or several omitted assistant replies between nonempty user or
  system text and the boundary must encode identically. Include a reply
  decoded from a completed response with no output items.
- [ ] Preserve a boundary on the omitted assistant reply itself.
  Never move a marker past an item actually sent, including an empty
  user item or a function call. Do not duplicate markers, add an item,
  mark the current hint, or introduce a boundary in the absence of a
  host mark on this path. Preserve the assistant and tool policy from
  S103, including the existing removal of unpaired tool results before
  encoding.
- [ ] Preserve the exact model capability gate and the legacy marker.
  Check a similar unlisted model. A foreign private block is not a
  host instruction. No change to the shared history, tool ordering,
  budgets, metering, provider selection or other wire formats.

This only changes the placement of a cache marker on the
Responses wire. Keep the existing chat span and usage signals. Do
not log prompts, emit new fields, promise a cache hit or contact a
hosted service in tests.
