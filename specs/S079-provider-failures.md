# S079 — Actionable failures at the provider boundary

Crates: simulacra-provider, simulacra-types. Extends S007, S075, S076 and S077.
A host needs a safe explanation and a retry decision. It must never have to
recognize a vendor's error prose or parse transport library strings.

## Acceptance

- [ ] Expose `provider_failure(&ProviderError) -> ProviderFailure`.
  Cover Auth, BadRequest (including malformed tool input), Budget,
  Overloaded, RateLimit, Server, Transport, Other, and
  `UsageLimit { resumes_at: Option<chrono::NaiveDateTime> }` (UTC).
  Do not alter the existing error taxonomy or retry semantics for
  transport, ordinary 429s or server errors. Keep structured data and
  Display output free of provider-supplied prose. Give each category
  a non-empty, safe description.
- [ ] Recognize response-body and response-chunk read errors by the
  existing exact adapter prefixes in Other, with no false positives on
  arbitrary text. They remain nonretryable since a request may have
  been served. Ordinary send failures remain retryable.
- [ ] Recognize a BadRequest beginning with exactly "You have reached
  your specified workspace API usage limits." or "You have reached your
  specified API usage limits." Only a following exact " You will regain
  access on YYYY-MM-DD at HH:MM UTC." with valid UTC calendar time may
  produce a timestamp. Reject short, signed, invalid dates, leap seconds
  and trailing junk without losing the quota classification. Preserve
  existing Anthropic message behavior on other bad requests.
- [ ] For direct OpenAI 429s and in-stream errors, identify exact codes
  `insufficient_quota`, `credit_balance_exhausted`,
  `organization_spend_limit_exceeded`, `project_spend_limit_exceeded`,
  `api_key_spend_limit_exceeded` and `organization_usage_limit_exceeded`
  as nonretryable ProviderError::UsageLimit. Inspect the HTTP 429 body
  for at most two seconds. Accept only complete JSON of at most 16 KiB.
  A larger declared length or accumulated body, interrupted or slow
  read, or invalid body keeps the original rate limit and its retry
  delay. Preserve the delay in ProviderFailure. Use the bounded
  `usage_limit` label in native quota error telemetry.
  Require an unambiguous error.code on HTTP 429. A positional array or
  duplicate error or code field is insufficient. Never infer billing from
  the type or message. Follow the
  [OpenAI error reference](https://developers.openai.com/api/docs/guides/error-codes).
  In a stream, treat `slow_down` and `rate_limit_error` as throttling,
  and `service_unavailable_error` as transient overload. Honor the
  S076 code-before-type precedence. Keep invalid API keys nonretryable.
  Reflect the new typed error in exhaustive matches.
  Preserve throttling and Retry-After
  on other 429s, including Gemini RESOURCE_EXHAUSTED without an explicit
  billing diagnosis. No inference from loose substrings, no retries
  added, no raw errors in telemetry. Exercise native HTTP and streaming
  error paths as well as the pure classifier.

Retain S007 error spans, metrics and logs on provider calls. The classifier
is a pure interpretation of an error and emits no duplicate events.
