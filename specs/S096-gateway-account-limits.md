# S096 — Recognize explicit account limits on gateway HTTP 429s

Crate: simulacra-provider. S079 defines the supported OpenAI account
codes. A Chat Completions gateway can forward the same error envelope.
The host must be able to distinguish those hard limits from throttling
without reading the error text.

## Acceptance

- [ ] On HTTP 429 in both gateway completion paths, map an unambiguous
  S079 account-limit code to nonretryable ProviderError::UsageLimit.
  Share the code and envelope policy with direct Responses. Support
  the legacy gateway client as well as ResolvedModel::gateway. Preserve
  all successful requests, gateway identifiers, headers, model IDs and
  the existing request format. Add no credential or configuration option.
- [ ] Inspect only a complete body of up to 16 KiB and wait at most
  two seconds after the response headers. An invalid body, oversized
  declared or actual length, interrupted read, timeout, ambiguous field,
  positional array, type or message alone or unknown code leaves a
  RateLimit and its Retry-After intact. Preserve unrelated status and
  send/read error semantics. Do not parse provider text at the host.
- [ ] Emit the existing S007 gateway signals, with the nonretryable
  event for a hard limit and retryable event for a throttle. No extra
  calls or stream events for an HTTP error. Never include the upstream
  body, secret or private diagnostic in the resulting 429 error,
  logs or spans. No new signals or metric labels.

Scope is HTTP 429. Other protocols and stream frames are unchanged.
