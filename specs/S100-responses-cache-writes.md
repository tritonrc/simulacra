# S100 — Account for writes to the OpenAI prompt cache

Scope is the direct Responses adapter in `simulacra-provider`. Extends
S059, S076 and S092. [OpenAI prompt caching](https://developers.openai.com/api/docs/guides/prompt-caching)
can price a cache write differently from a read or an ordinary input token.
All three are part of the input count. The existing `TokenUsage` already
represents them. The caller owns pricing and budget settlement.

## Acceptance

- [ ] Read `usage.input_tokens_details.cache_write_tokens` as
  `cache_write_input_tokens`. Keep `cached_tokens` as the read count.
  Preserve the input and output totals, including reasoning in output.
  Never add cache tokens to either total or count nested write details
  a second time. A missing or null details object or optional counter
  contributes zero for the missing counters.
- [ ] Each supplied count must be an unsigned 64-bit integer. A non-null
  details value must be an object. Reject invalid counts or a combined
  read and write count above input, even if adding them would overflow.
  Allow equality. Use the existing private malformed-response error.
  Do not release an executable tool or rejected usage for invalid data.
- [ ] Apply the same accounting to buffered and forced calls and the
  authoritative completed or incomplete stream event. Preserve verified
  counts on an unoffered tool error under S092. Keep the existing S059
  cache metrics accurate for successful calls. No new labels, request
  fields, settings, retries or changes to Chat Completions.

Use deterministic local HTTP fixtures. Include a cold write and a later
read of the same prefix, and a mixed read and write in a single response.
