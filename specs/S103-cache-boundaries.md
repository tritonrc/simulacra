# S103 — Keep reusable history eligible when a wake changes

Scope is `simulacra-provider`. Extends S065, S074 and S076.
[OpenAI's implicit cache](https://developers.openai.com/api/docs/guides/prompt-caching)
writes through the latest eligible message. A short-lived block near
the end of a request can prevent reuse of the preceding history on the
next wake. A live Astra comparison with a changing suffix read zero
tokens after a long tool result by default and 1,257 with a breakpoint.
For an assistant reply the corresponding counts were zero and 1,210.
The assistant boundary must still be in the next request for lookup.

## Acceptance

- [ ] Expose the existing `cache_breakpoint_before()` at the same
  public path to hosts of any direct provider. It marks the boundary
  before the annotated non-system message. Use runtime metadata like
  S074. Read the existing Anthropic marker too. Never send the metadata
  itself, or interpret a foreign private block as a host instruction.
  Preserve S065 automatic and explicit behavior and tool breakpoints.
- [ ] On the six direct OpenAI models verified for explicit caching
  (`gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-6.1-terra`, `gpt-6-sol`,
  `gpt-6-luna`, `gpt-5.6-sol`), retain implicit caching. Mark the end
  of each nonempty assistant text item and plain text tool result in
  replayed history, including earlier ones when the history grows.
  Also mark a nonempty system or user text immediately before a host
  boundary. Mark only existing text, once, as an `input_text` part with
  `prompt_cache_breakpoint: {"mode":"explicit"}`. Use the same policy
  on buffered, forced and streamed requests. These are lookup locations.
  The API chooses up to four writes, including the implicit one.
- [ ] Keep the text, role, phase, call IDs, arguments, reasoning items,
  inline media and tool definitions intact and in order. No markers on
  reasoning, calls, multimodal results, empty text, or the active hint.
  Keep just the current hint at the tail. Never insert a message, pad a
  prompt, send a cache key, extend retention or enable response storage.
  No request markers for unknown model IDs, gateways, or Gemini, which
  uses [implicit caching](https://aistudio.google.com/docs/caching).
  No changes to selection, budgets, metering, replay state or telemetry.

## Upgrading

The public helper now returns a block with provider `simulacra`.
Both that block and the old `anthropic` marker work with this version.
Older binaries ignore the new marker on rollback. Hosts that persist
markers should regenerate them at request assembly when rolling back.
Neither form belongs in user-visible text.

A custom `with_base_url` on a direct route keeps the selected model's
capabilities. For a listed OpenAI ID, confirm that the deployment
accepts the explicit field on replayed text, including tool results.
A Chat Completions gateway receives no explicit markers.

## Verification

Test captured requests against local HTTP fixtures. Check a changed
suffix and a growing conversation. No API credentials, vendor calls
or assumptions about a guaranteed hit in automated tests.
