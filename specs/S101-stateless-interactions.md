# S101 — Accept stateless Gemini replies without an interaction ID

Scope is the Gemini adapter in `simulacra-provider`. Extends S077 and S092.
With [stateless Interactions](https://ai.google.dev/gemini-api/docs/interactions)
(`store: false`), a successful response can omit the interaction ID.
Carbon omits it in buffered responses and in both the creation and
completion events of a stream. Function calls still have their own IDs.

## Acceptance

- [ ] Accept a missing top-level interaction ID in an otherwise valid
  stateless response. Return `provider_response_id: None` in that case.
  Preserve any valid ID verbatim. Reject an explicitly null, non-string
  or blank ID. Validate the ID before classifying diagnostics inside
  the interaction. An optional ID can be absent without changing that
  classification. Never synthesize an interaction ID from a call ID
  or a signature.
- [ ] Apply the same rules to buffered text, forced tools and streaming.
  In SSE, if creation supplies an ID, require that ID at completion,
  even on failure. A missing or conflicting required ID fails before
  classifying the interaction's diagnostics. Event-level errors
  keep their existing handling. Accept a terminal ID without a
  creation ID. Reject invalid or conflicting creation IDs.
  A completion without steps can still finish the indexed, stopped
  steps of a stateless stream.
- [ ] Keep model, final usage (including cached input and thoughts),
  finish reason, text and call validation independent of that optional
  ID. Missing or invalid function call IDs cannot authorize tools.
  A reply without an interaction ID cannot bypass missing usage or
  output checks. Keep thought signatures private and replay them in
  order with the actual call and result IDs. Continue to send
  `store: false` and no `previous_interaction_id`.

Use local HTTP fixtures for the omitted-ID response shapes. No API
credentials or network access to Google are needed for this suite.
