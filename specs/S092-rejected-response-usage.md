# S092 — Carry verified usage out of a rejected model reply

Crates: simulacra-types and simulacra-provider. Extends S081.
An API can charge for a complete response even when it names a tool
that was never offered. The host needs its counts without the rejected
output or a fabricated successful reply.

## Acceptance

- [ ] Expose `ProviderError::rejected_usage(&self) -> Option<&TokenUsage>`.
  For a complete, decoded Responses or Interactions reply rejected for an
  unoffered call, return a non-retryable `UnofferedTool { usage: TokenUsage }`
  error. Carry exactly the normalized counts the response would have
  supplied, including cache reads and writes. Do not leak the rejected
  message, tool names, arguments, IDs or provider-specific metadata.
- [ ] Exercise buffered, forced and streamed calls. Preserve the existing
  bounded diagnostic, failure classification, one HTTP request and S007
  usage and timing. Never expose rejected calls for execution. Keep the
  provider budget unchanged. The caller owns accounting.
- [ ] Preserve existing errors without usage for local validation,
  HTTP failure, malformed or unfinished streams and corrupt responses.
  Use only verified usage from a complete reply. Preserve successful
  responses, including ordinary alias restoration.

This extends the public error enum. A host matching the enum exhaustively
must handle the new case. Consumers that only need a safe category can
use `provider_failure`. Runtime and host accounting are separate changes.
