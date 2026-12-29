# S083 — Bound individual requests within a multi-turn budget

Crate: simulacra-provider. Extends S076 and S077.

A run budget is shared across calls. The host can give a child four
million tokens to complete a task. Sending the full remaining balance
as the limit for one response can exceed the accepted output range.

## Acceptance

- [ ] For direct OpenAI Responses requests with a finite budget, send
  the smaller of the remaining allowance and 16,384 as
  `max_output_tokens`. Use the same rule for Gemini Interactions with a
  ceiling of 65,536 at `generation_config.max_output_tokens`. Exercise
  ordinary, streamed and forced calls. Verify both a multi-million-token
  balance and a remaining balance just below each ceiling.
- [ ] Keep zero as unlimited and omit the wire field in that case.
  Preserve the side-call minimum policy, preflight rejection of exhausted
  budgets and the Responses minimum of 16. Leave charging to the runtime.
  A per-call ceiling must never reduce the total run budget.
- [ ] Keep legacy Anthropic and gateway policy unchanged. No new
  environment lookups, model-name parsing or host-side exceptions.

These are conservative limits for requests with an explicit allowance.
For example, see the output limits for
[GPT-4o](https://developers.openai.com/api/docs/models/gpt-4o),
[GPT-5.4](https://developers.openai.com/api/docs/models/gpt-5.4)
and [Gemini 3.8 Flash](https://ai.google.dev/gemini-api/docs/models/gemini-3.8-flash).
An unlimited run leaves the provider's own per-response defaults intact.
Keep S007 telemetry. Exercise this through the public provider and
loopback HTTP fixtures. Do not add network discovery or telemetry events.
