# S082 — Omit stale OpenAI metadata after text edits

Crate: simulacra-provider. Extends S076 and S077. The host may compact or edit
assistant text while keeping the original private position markers. A
byte count cannot distinguish new text from the text that was removed.

## Acceptance

- [ ] A Responses follow-up with unchanged text preserves its reasoning,
  text segments, phases and tool order as in S076. It still works after
  serializing and hydrating a message. Plain history without markers
  remains valid.
- [ ] If the original assistant text positions no longer match, do not
  guess which reasoning or phase belongs to the edited text. Send the
  current assistant text once, without stale text metadata. Cover a
  removed first segment, equal-length replacement, truncation to a
  marker and complete removal. Do not lose current text, duplicate
  it, or replay any removed text, reasoning or calls.
- [ ] A surviving tool call still carries its own preceding reasoning and
  its matching result when the assistant text changes. Do not change tool
  arguments, IDs or the tool permission boundary. A removed call cannot
  donate its reasoning to replacement text.

- [ ] Verify the identity of all text segments together. If even one
  segment changed, treat the whole visible text as edited. A marker
  from an earlier development build with only a byte count cannot
  establish identity. In that case take the same conservative path as
  for an edit, even when the length of every segment still matches.
- [ ] Gemini uses the same text positions. Hydrating an unchanged
  response preserves multiple model outputs in order with calls and
  thoughts. After an edit, send the current text once at the first
  text position, keep Gemini thought signatures in order as S077
  requires, and preserve surviving calls and matching results.

Do not store another copy of the visible content in the markers, emit
metadata in logs, or send internal position markers on the wire. Preserve
the normal S076 telemetry. Test with HTTP fixtures through the public
provider, including the request that follows a real response.
