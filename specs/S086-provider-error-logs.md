# S086 — Keep rejected request details out of provider telemetry

Crate: simulacra-provider. Extends S007, S010 and S075.

A provider error message can contain arbitrary fragments of user input.
The gateway already logs a category and status. Give the Messages adapter
the same protection. Keep the existing return types for hosts that need
to interpret quota and retry information. This replaces the earlier
S007 requirement for masked upstream text in Messages logs.

## Acceptance

- [x] For buffered and streamed Messages HTTP failures, record the HTTP
  status and existing error category without provider text, credentials
  or body bytes. Retain the expected severity and chat span. Cover a
  rejection, rate limit and server error on both paths. Check the raw
  tracing fields, including repeated fields named message.
- [x] Preserve classification, secret scrubbing in returned errors and
  ordinary Retry-After hints on Messages and Chat Completions. Convert
  integer seconds to milliseconds with saturation, as on direct routes.
  Extreme representable values must not panic or wrap on either path.

Tests use private loopback servers. Check real provider log records,
traces and metrics with Aniani. No new retry, metric or error variant.
