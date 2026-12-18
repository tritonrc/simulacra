# S069 — Anthropic Requests From a Host That Edits History

**Status:** Active — implemented
**Crates involved:** `simulacra-provider`

## Dependencies

- **S007** — the Anthropic provider and its request and response shapes

## Why this spec exists

A thinking block from a recent Claude model is bound to the conversation
before it. A context strategy that rewrites an earlier message, as observation
masking does to an old tool result, invalidates every thinking block after the
rewrite. Models that enforce the binding reject the next request:

```text
messages.3.content.0: Invalid `signature` in `thinking` block. The block is
bound to a different conversation.
```

On a model that enforces it (`claude-fable-5-2`, `claude-mythos-5-2`), a
three-call tool conversation succeeds with its history unchanged, fails with
that 400 once the first tool result is elided, and succeeds again when the
request asks for invalidated blocks to be dropped. An in-process child masks tool results on every call past its
recency window, so on such a model it fails for the rest of its run.

## Contract

- `AnthropicProvider::with_history_edits()` declares that the host edits
  earlier messages between calls. It is off by default, so existing hosts
  send byte-identical requests. `history_edits()` reports the setting, so a
  host can test its own wiring.
- When on, every request carries the header
  `anthropic-beta: thinking-binding-controls-2026-08-01` and the body field
  `"thinking": {"type": "adaptive", "block_binding":
  {"prefix_mismatch_behavior": "drop_block"}}`. Anthropic then drops the
  first invalidated thinking block and every thinking block after it, and
  answers the request.
- Both the synchronous and the streaming paths send it, and so does a request
  that forces a tool.
- The host chooses which models to opt in. A model that predates adaptive
  thinking rejects the field.
- Each response lists what was dropped in `input_transformations`, on the
  message object (in `message_start` when streaming). The provider emits one
  counter event per reason among the entries of type `thinking_dropped`:
  `simulacra.provider.thinking_blocks_dropped = <count>` with `reason` and
  `model`. `reason` is the entry's own when it is `prefix_binding_mismatch`,
  `model_binding_mismatch` or `organization_binding_mismatch`, and `other`
  for anything else. Entries of any other type are ignored.
- A response without `input_transformations`, or with none of type
  `thinking_dropped`, emits no such event.
- The field is telemetry. A value that is not a list (`null`, an object) is
  ignored, and the reply is parsed as if the field were absent, whether or
  not history edits are declared.
- A JSON reply to a streaming call, and a streamed reply to a synchronous
  call, are counted the same way.

## Assertions

- [x] With history edits declared, `chat`, `chat_stream` and
  `chat_forcing_tool` each send the beta header and the `thinking` field
  above.
- [x] By default none of the three sends an `anthropic-beta` header or a
  `thinking` field.
- [x] `history_edits()` is false by default and true after opting in.
- [x] Declaring history edits changes nothing else in the request body.
- [x] A synchronous response listing dropped thinking blocks emits the
  counter event with the count for each reason; the reply is otherwise parsed
  as usual.
- [x] A streamed response listing them in `message_start` does the same.
- [x] An unrecognized reason is counted as `other`; an entry of another type
  is not counted.
- [x] A response with no `input_transformations`, or an empty one, emits no
  counter event.
- [x] A JSON reply to `chat_stream` and a streamed reply to `chat` emit the
  counter event.
- [x] A reply whose `input_transformations` is not a list is parsed as usual
  and emits no counter event, with history edits declared or not.

## Out of Scope

- Keeping the thinking blocks: a context strategy that only appends, or
  Anthropic's server-side tool-result clearing.
- Choosing `"error"` over `"drop_block"`.
- The OpenAI-compatible provider, which replays no thinking blocks.
