# S007 — Provider Trait

**Status:** Active
**Crate:** `simulacra-provider`

## Behavior

1. `Provider` trait: `async fn chat(&self, messages, tools, budget) -> Result<ProviderResponse>`.
2. Provider implementations handle HTTP, auth, serialization, and retry internally.
3. Budget is checked before making the API call. If budget is exhausted, return error without calling the API.
4. `ProviderResponse` includes `message`, `token_usage`, `finish_reason`, and `provider_response_id`.
5. Streaming responses are delivered through the S050 provider streaming contract; final `ProviderResponse` is assembled from the stream.
6. Provider errors are typed: `RateLimit`, `AuthError`, `BadRequest`, `ServerError`, `Transport`, `BudgetExhausted`.
7. Provider-native response blocks that are required for continuation (for example Anthropic `thinking` and `redacted_thinking` blocks) are preserved on `Message.provider_content`.
8. Anthropic signed thinking blocks keep their `signature`; redacted thinking blocks keep their encrypted `data`. Continued tool-use requests send those provider-native blocks back before the assistant tool-use block.
9. `AnthropicProvider::chat_forcing_tool(messages, tools, budget, tool_name)` is `chat` with one difference: the request carries `tool_choice: {"type": "tool", "name": tool_name}`, so the model must answer with a call of that tool. Everything else is `chat`'s: the budget check before the call, the output cap, prompt caching, the headers, the error mapping, the usage it returns, and the span and metrics. `chat` and `chat_stream` never send `tool_choice`. The provider does not check that `tool_name` is one of `tools`, and does not work around a model that rejects a forced tool: the API's 400 comes back as `BadRequest`. S075 also exposes the method through `Provider`.
10. `AnthropicProvider::with_base_url(base_url)` sends `chat`, `chat_stream` and `chat_forcing_tool` to `<base_url>/v1/messages` instead of `https://api.anthropic.com/v1/messages`. The base URL's own path and query are kept, and trailing `/`s on the path are dropped before the suffix is joined. The suffix is always `/v1/messages`: a base URL that already ends in `/v1` posts to `.../v1/v1/messages`. The headers and the body are unchanged. The `chat` span's `server.address` and `server.port` are the host and port of the endpoint the request goes to: the scheme's default port when the URL names none, and an IPv6 address without its brackets. A base URL that is not a URL, whose scheme is not `http` or `https`, or that carries a user name or password, fails the call with `ProviderError::Other` before any request is sent, as `OpenAiProvider` does: credentials travel only in headers. The budget is still checked first, so a call with an exhausted budget returns `BudgetExhausted` whatever the base URL.
11. Error text that `AnthropicProvider` builds from what an endpoint sent is masked and bounded before it is returned to callers of `chat`, `chat_stream` and `chat_forcing_tool`. An endpoint can echo what it was sent. S086 keeps upstream text out of HTTP rejection logs, which carry the status and error category. Every literal occurrence of the API key is replaced by `<redacted>`, and text longer than 512 characters is cut to 512, ending in `...`, as `OpenAiProvider` does. This covers the message of a non-200 reply, its raw body when it is not the API's error shape, a streamed `error` event, and the parser's message for a reply that cannot be parsed, which can quote the reply. A streamed `error` event becomes the error its `type` names as sent: masking changes the text of an error and never which error it is. Where the provider adds its own words around the upstream text, the whole text is masked and bounded. An error that carries no text, such as a rate limit, has nothing to mask. Outside this behaviour: a key the endpoint sends back re-encoded (JSON escapes, percent-encoding) is not recognised; the content of a reply (its text, tool names and tool arguments) is the model's output and not error text; and a token carried in a base URL's path or query is not masked, because credentials belong in the key.

## Assertions

- [x] Provider checks budget before API call. **Tested in `budget_exhausted_returns_error_without_http_call` — fake HTTP client panics if called, proving no request was made.**
- [x] `ProviderResponse` includes token usage. **Tested in `successful_text_response_maps_correctly` and `provider_returns_usage_without_mutating_budget`.**
- [x] Rate limit error is retryable. **Tested in `rate_limit_429_is_retryable_with_retry_after`.**
- [x] Auth error is not retryable. **Tested in `auth_error_401_is_not_retryable`.**
- [x] Streaming responses are assembled into final ProviderResponse. **Tested in `streaming_event_stream_is_assembled_into_final_provider_response`. SSE events parsed and assembled into ProviderResponse.**
- [x] Streaming-capable providers emit text deltas while assembling the final response. **Covered by S050 tests `streaming_provider_emits_openai_text_deltas_and_assembles_final_response` and `streaming_provider_emits_anthropic_text_deltas_and_assembles_final_response`.**
- [x] Provider trait is object-safe (`Box<dyn Provider>`). **Tested in `provider_trait_is_object_safe` but not listed as spec assertion — adding.**
- [x] `ServerError` is retryable. **Tested via `Overloaded` (529) but no explicit 500 test.**
- [x] `BadRequest` is not retryable. **Tested in `bad_request_400_is_not_retryable`.**
- [x] Reqwest connection/request failures and request timeouts raised while sending buffered or streaming requests are returned as `Transport` and are retryable; local request-builder failures are non-retryable and are not `Transport`. **Tested in the buffered and streaming `reqwest_*_is_transport_and_retryable` cases for both Anthropic and OpenAI plus `reqwest_builder_failure_is_non_retryable_and_not_transport`.**
- [x] Provider does not mutate budget — caller is responsible for updating usage. **Tested in `provider_returns_usage_without_mutating_budget`.**
- [x] Multiple provider backends can be selected by configuration (Anthropic, OpenAI, etc.). **Stub OpenAiProvider added. Tested in `crate_exposes_multiple_backends_for_configuration_selection`.**
- [x] Anthropic `thinking` and `redacted_thinking` response blocks are parsed into provider-native message content without becoming visible assistant text. **Tested in `thinking_response_blocks_do_not_break_text_mapping` and `thinking_response_blocks_do_not_break_tool_use_mapping`.**
- [x] Anthropic streaming preserves thinking text, `signature_delta`, and redacted thinking blocks on the final `ProviderResponse`. **Tested in `streaming_thinking_blocks_round_trip_on_final_response`.**
- [x] Anthropic tool-use continuation requests reserialize provider-native thinking blocks. **Tested in `build_request_parts_preserves_anthropic_thinking_blocks_on_assistant_tool_use` and `streaming_thinking_blocks_round_trip_on_final_response`.**
- [x] Runtime history, journaling, and replay resume preserve provider-native content across a tool-use round trip. **Tested in `provider_native_content_survives_tool_round_trip` and `replay_resume_preserves_provider_native_content_for_live_continuation`.**
- [x] Missing Anthropic thinking signatures are surfaced as a warning before request serialization. **Tested in `build_request_parts_warns_for_unsigned_anthropic_thinking_blocks`.**

### Forced tool (Anthropic)

- [x] A `chat_forcing_tool` request body carries `tool_choice` equal to `{"type": "tool", "name": <tool_name>}`, and with that key removed it equals the body `chat` sends for the same messages, tools and budget.
- [x] The same holds with prompt caching on: the forced request carries the `cache_control` that `chat`'s does.
- [x] `chat` and `chat_stream` request bodies carry no `tool_choice` key.
- [x] A `chat_forcing_tool` reply that ended with `tool_use` and holds a `tool_use` block comes back as a `ProviderResponse` with that tool call, finish reason `ToolUse` and the reply's token usage, as `chat` maps it.
- [x] A `chat_forcing_tool` request carries the headers `chat` sends for the same provider.
- [x] `chat_forcing_tool` with an exhausted budget returns `BudgetExhausted` and sends no request.
- [x] `chat_forcing_tool` sends `max_tokens` as `chat` does: the provider's cap, lowered to what remains of a non-zero budget.
- [x] A 400 answering a `chat_forcing_tool` request comes back as `BadRequest`, which is not retryable.
- [x] A `chat_forcing_tool` call produces the `chat {model}` span with the token attributes `chat` records.

### Endpoint (Anthropic)

- [x] Without `with_base_url`, `chat`, `chat_stream` and `chat_forcing_tool` each post to `https://api.anthropic.com/v1/messages`
- [x] With `with_base_url("http://127.0.0.1:8080")`, each of the three posts to `http://127.0.0.1:8080/v1/messages`
- [x] A base URL with a path keeps it (`https://gateway.example/anthropic` posts to `https://gateway.example/anthropic/v1/messages`), and a trailing `/` on the base URL is not doubled, nor are several
- [x] The headers and the body of a request are the same with and without a base URL
- [x] The `chat` span's `server.address` and `server.port` are `api.anthropic.com` and 443 without a base URL, `127.0.0.1` and 8080 for `http://127.0.0.1:8080`, and `gateway.example` and 443 for `https://gateway.example/anthropic`, on `chat`, `chat_stream` and `chat_forcing_tool`
- [x] A base URL that is not a URL fails `chat`, `chat_stream` and `chat_forcing_tool` with `ProviderError::Other` and no request is sent
- [x] A base URL carrying a user name or a password fails the call with `ProviderError::Other`, no request is sent, and the error's text contains neither
- [x] A base URL's query is kept after the joined path (`https://gateway.example/anthropic?api-version=1` posts to `https://gateway.example/anthropic/v1/messages?api-version=1`), and a base URL ending in `/v1` posts to `.../v1/v1/messages`
- [x] `chat_stream` sends through the HTTP client's streaming call and `chat` and `chat_forcing_tool` through its buffered call, each to the configured endpoint
- [x] For `http://[::1]:8080` the request goes to `http://[::1]:8080/v1/messages` and the span's `server.address` is `::1` and `server.port` 8080
- [x] A base URL whose scheme is not `http` or `https` (`ftp://gateway.example`, `ws://gateway.example:8080`, `file:///tmp/x`) fails `chat`, `chat_stream` and `chat_forcing_tool` with `ProviderError::Other` and no request is sent
- [x] With an exhausted budget and a base URL that is not a URL, each of the three returns `BudgetExhausted` and no request is sent

### Upstream error text (Anthropic)

- [x] A non-200 reply whose error message contains the API key comes back, on `chat`, `chat_stream` and `chat_forcing_tool`, as an error whose `Display` and `Debug` text contain `<redacted>` and not the key, for a 400, a 401, a 500 and a 529
- [x] The same holds when the body is not the API's error shape and the raw body is used
- [x] An upstream message longer than 512 characters is cut to 512 characters ending in `...`; one of 512 or fewer is returned whole
- [x] Per S086, the provider log for a non-200 reply, including a 429, records HTTP status and category. Only returned errors may carry masked upstream text.
- [x] A streamed `error` event whose message contains the API key comes back masked, from `chat_stream` and from a `chat` whose reply is an event stream
- [x] A 200 reply that cannot be parsed, whose parse failure quotes the API key, comes back as an error whose text contains `<redacted>` and not the key, on `chat`, `chat_stream` and `chat_forcing_tool`
- [x] A streamed `error` event is the error its `type` names even when that type contains the key's text: with the API key `permission`, a `permission_error` event is an `AuthError` whose text does not contain the key
- [x] A streamed `error` event of an unrecognised type with a message longer than 512 characters comes back as text of 512 characters ending in `...`
- [x] S086 supersedes the earlier logging rule. Omit the entire upstream message from provider telemetry, including text surrounding a masked key.

## Observability (see S010 for conventions)

- [x] Every LLM call produces a span named `chat {model}` with all required `gen_ai.*` attributes from S010. **Tested in `chat_emits_span_with_required_gen_ai_attributes` and `chat_span_sets_otel_name_to_chat_and_model`.**
- [x] `gen_ai.usage.input_tokens` and `gen_ai.usage.output_tokens` are set on the span after response. **Tested in `token_counts_recorded_on_span` and `token_usage_attributes_are_recorded_as_numeric_fields`.**
- [x] `gen_ai.client.token.usage` histogram records token counts by operation and model. **Tested in `token_usage_histogram_is_recorded_with_operation_and_model_labels`.**
- [x] `gen_ai.client.operation.duration` histogram records call duration by operation and model. **Tested in `operation_duration_histogram_is_recorded_with_operation_and_model_labels`.**
- [x] `simulacra.tool.calls` counter is incremented per tool call with `tool_name` and `source`. **Tested in `tool_call_counter_increments_per_returned_tool_call_with_name_and_source`.**
- [x] Provider errors are logged at `WARN` (retryable) or `ERROR` (non-retryable) with bounded error details per S086. **Tested in `retryable_provider_errors_are_logged_at_warn_with_error_details` and `non_retryable_provider_errors_are_logged_at_error_with_error_details`.**
