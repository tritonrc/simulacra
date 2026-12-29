# S076 — OpenAI Responses for embedded agents

Crate: simulacra-provider. Extends S007, S050, S059, S063, S072 and S075.
The existing OpenAiProvider is the Chat Completions compatibility client.
Keep that API, its feature and its wire behavior. Only a direct OpenAI route
uses Responses. Follow the [Responses stream reference](https://developers.openai.com/api/reference/resources/responses/streaming-events)
and [function calling guide](https://developers.openai.com/api/docs/guides/function-calling).

## Acceptance

- [ ] With feature `openai`, `openai/<model>` selects `OPENAI_API_KEY`
  and the provider label `openai`. A bound model's agent and side call
  send Bearer-authenticated JSON to `https://api.openai.com/v1/responses`
  (or the explicit S075 base plus `/v1/responses`). No ambient gateway
  configuration. Set `store: false` with stateless encrypted reasoning.
  Expose the S075 profile and a side-call floor of 1024 tokens.
  Check budget before IO. With a limited budget, cap `max_output_tokens`
  at the remaining allowance, omit it for unlimited. If fewer than 16
  tokens remain, return BudgetExhausted before IO. Never raise the
  caller's limit to meet the Responses minimum. Report the actual
  tokens used and configured limit. Never charge here.
- [ ] Send normalized, ordered history. Preserve system instructions,
  conversation text and the current request hint only. Translate the
  registered tools to flat function definitions with the original schema
  and `strict: false` to preserve optional fields. Only a forced call sets
  named `tool_choice`. Send no provider-hosted tools.
- [ ] Map output text, concurrent function calls, result messages and
  usage through the shared types. Pair on `call_id`, never the output
  item id. Replay opaque encrypted reasoning and item order from this
  adapter during a tool continuation without duplicating text or calls,
  exposing private items to users, or replaying a removed tool call.
  Preserve the assistant message phase when present. Only replay
  reasoning followed in that assistant message by surviving text or
  a call. When an edit drops an item from the middle of the original
  sequence, drop the reasoning that introduced the removed item too.
  A reasoning item belongs to the next nonempty text or call in the
  original order. An empty text part or empty content array is not a
  target. A refusal or discarded partial call breaks this association,
  even if later text remains. Drop orphaned reasoning after refusals
  and truncation. Plain history with no private items must work. Ignore foreign private blocks. For tool results, use S063
  image handling. Send inline images as input_image data URLs and pass
  through explicit image URLs. An unrepresentable image gets a warning
  and an unavailable notice without exposing provider file IDs.
- [ ] Extract logical input, cached input (subset), and output tokens
  (already include reasoning), response id and model. Completed calls
  finish as ToolUse, completed text as EndTurn, refusals and content
  filtering as Refusal, output exhaustion as MaxTokens. Unknown stops
  and missing status fail closed. Refused or partial calls never dispatch.
  With valid usage, empty completed text, empty output or message
  content arrays and reasoning-only completions end the turn and
  account for usage. Missing or malformed output and
  usage, or cache reads exceeding total input, are errors.
  Reject malformed arguments, missing or duplicate call ids, and
  malformed response shapes without echoing raw payloads.
- [ ] Streaming requests send `stream: true`. Process SSE incrementally,
  including split events, UTF-8, CRLF and comments. Emit live text and
  correlated tool argument deltas. Assemble the authoritative response
  from the terminal completed/incomplete event without repeating content.
  A failed stream, in-band error or EOF without a terminal event cannot
  succeed. No tool executes from a delta.
- [ ] Use the shared redirect, timeout, scrubbed error and retry conventions.
  Distinguish authentication, malformed request, transient 429 with
  Retry-After and 5xx. Recognize both flat
  and nested in-stream errors and distinguish retryable overload or
  server failures from invalid requests. Classify a known error code
  first, then a known type if the code is missing or unknown. Treat an
  SSE error event as a failure even if its data has a different type. Never
  include credentials in errors, Debug or telemetry. No automatic retries inside the adapter.
- [ ] Buffered, forced and streamed calls emit S007 chat spans with provider,
  model, finish and token attributes, operation duration and token/cache
  metrics, and error logs of the appropriate severity. Use the requested
  model for attribution even when the response model differs. Keep
  rejected local budgets visible on the span and in logs. Measure
  duration only for attempted HTTP calls. Tag failed durations with the
  same bounded error.type as the span.

Use offline fixtures over the production HTTP path. Keep the HTTP/SSE
and telemetry plumbing reusable by the Gemini adapter. Model-specific
wire encoders and parsers stay in their own modules.
