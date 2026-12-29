# S084 — Preserve Gemini text at tool cutoffs and validate wire inputs

Crate: simulacra-provider. Extends S077. Follow-up on v1 boundary cases.

## Acceptance

- [ ] An error-free incomplete snapshot may omit one or more
  interrupted trailing function calls. Keep the text, final usage and
  MaxTokens outcome. Never dispatch unfinished calls. Reject omitted
  text, conflicting steps and any dropped step on a completed or
  requires_action reply. Omitted trailing calls must follow the
  snapshot without gaps in step indexes.
  When an incomplete event has no steps field, require contiguous
  streamed indexes from zero. Discard unfinished calls and keep text.
- [ ] Read the latest cumulative usage from step.delta metadata,
  including a text_annotation_delta with no visible text. A null
  interim usage carries no update. Reject a non-null error even on
  a known lifecycle event before any later completion can grant
  success. Preserve typed diagnostics. A snapshotted tool needs an
  explicit arguments object. With no final steps field, complete JSON
  deltas on a stopped call suffice. Never infer {}
  from absent arguments. A missing suffix may be appended only for
  an exact byte prefix of the serialized final arguments.
- [ ] Accept Gemini v1 inline image media types image/png, image/jpeg,
  image/webp, image/heic, image/heif and image/gif. Use the S077
  unavailable notice and warning for other MIME types. Preserve
  surrounding text and never expose the unsupported bytes in a
  request, log or error.

The [v1 Interactions reference](https://aistudio.google.com/api-reference/interactions-api?api-version=v1)
defines ImageContent media types and requires an arguments object on
a function call. Verify via loopback fixtures. Keep the existing provider
signals and warning counts. No tool permission or host changes.
