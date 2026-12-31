# S088 — Keep native response metadata out of telemetry

Crate: simulacra-provider. Extends S010, S076, S077, S081 and S086.

Response identifiers and the model name supplied by the endpoint are
untrusted, even on a successful request. Either can echo private input.
The response object is for the caller. Telemetry uses the requested
model from the binding.

## Acceptance

- [ ] For direct OpenAI Responses and Gemini Interactions, omit
  `gen_ai.response.id` and `gen_ai.response.model` from provider spans.
  Do not export the returned ID or model on any log, event or metric.
  Exercise buffered, streamed and forced calls through the real HTTP
  clients. Include an echoed credential and distinct private markers.
- [ ] Preserve the validated ID and returned model in ProviderResponse.
  Keep requested model, provider, bounded finish reason, timing, token
  and cache attribution. A real response model may differ from the
  requested alias. A successful reply still contains its text or
  registered tool and is metered once.

The existing native caller and continuation contracts are unchanged.
Keep the Messages and Chat Completions adapters unchanged. No extra
network operations, journal entries or capabilities.
