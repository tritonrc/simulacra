# S074: Request hints keep the prompt cache

**Status** Active. **Crates** `simulacra-types`, `simulacra-runtime`,
`simulacra-provider`.

Providers cache a request by its prefix. A hint (S072) placed with the
leading system messages changes that prefix, so every new hint pays for the
whole conversation again. A hint therefore ends the request, and each
provider sends it in a form its model accepts.

A model that binds its reasoning to the exact request behind it also needs
earlier hints to stay where they were. The loop keeps them for as long as it
runs. A hint still guides one request: once another message follows it,
providers send it cleared or leave it out.

## Acceptance

- [ ] The current hint is the last message of the request. Later requests in
  the same loop repeat it right before the reply it led to, so each request
  extends the one before. The provider's call ids and signed blocks identify
  the reply. A hint is forgotten once its reply is gone, whether compacted,
  replaced or taken back, and a reply of plain text keeps none. A failed call
  leaves no hint behind.
- [ ] Anthropic models documented to accept it get each hint as a system
  message with `clear_at: "next_user_message"` and the matching beta header.
  The header is sent only with such a message. The position rules hold: a
  hint that would precede a user message is dropped.
- [ ] Other Anthropic models get only the current hint, as labelled user
  text. With prompt caching on, the cached prefix ends just before it.
- [ ] OpenAI models get only the current hint, as a trailing `developer`
  message. Any other model behind a compatible gateway gets labelled user
  text, because it may reject a system message that is not first or have it
  moved to the front. That text joins a user message it directly follows.
- [ ] The loop keeps hints out of the transcript, journal and logs, so a loop
  resumed from its journal does not restore them.
