# S102 — Preserve long shared prefixes on verified native models

Scope is `simulacra-provider`. Extends S075–S077, S080 and S099. A
sliding window that drops a different old exchange at each tool step
breaks reuse of all history after that point. For direct models with
a verified million-token window, use the existing long-context agent
target of 400,000 estimated tokens. This leaves headroom for estimation
error, tools and generation. It can increase both input size and the
cost of a cold request. A provider still decides whether to serve a hit.

## Acceptance

- [ ] For direct OpenAI Responses set the bound profile's
  `context_token_limit` to `Some(400_000)` for these exact IDs:
  `gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-6.1-terra`, `gpt-6-sol`,
  `gpt-6-luna`, `gpt-5.6-sol`.
- [ ] Apply that target to these exact Gemini Interactions IDs:
  `gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`,
  `gemini-3.8-flash`, `gemini-3.7-flash`, `gemini-3.5-flash-lite`.
- [ ] Keep the current conservative fallback for other direct IDs,
  including near matches, unknown versions and a listed name under
  the other provider. A gateway with the same bare ID keeps the host's
  configured profile. Keep Claude policy, image estimates, output caps
  and side-call floors unchanged. The binding and both clients must
  agree on their profile, including with a custom endpoint.
- [ ] Keep this information at model resolution. S080 still gives
  precedence to explicit limits and remaining budgets. S099 hydration
  and native children consume the same profile. No runtime model
  discovery, new host branch, cache directive or change to storage,
  replay format or billing. Exercise the profile through the public API
  without credentials or calls to external providers.

## Upgrading

Cache discounts change the dollar cost. The full input on every turn,
including cached tokens, still counts against a finite `max_tokens`
budget. Keeping longer histories can exhaust that budget in fewer turns.
Check the run budget before upgrading. A host that needs the old window
can set `AgentLoopConfig.context_token_limit` to `Some(128_000)`.

Replay checks the message count after compaction. For journals recorded
with the former implicit target on any of these twelve models, set
`AgentLoopConfig.context_token_limit` to `Some(128_000)` for replay.
Keep the original strategy and image estimate. A larger target can
keep extra messages and cause replay to diverge. See
[S080](S080-embedded-child-profiles.md#replaying-older-journals).
Keep the original build for runs whose child targets the host cannot pin.

A custom service origin uses the same direct model profile. Check that
it supports the advertised window, including for native children. For
a smaller Chat Completions deployment use a gateway with its own limit.

## Verified windows

The [OpenAI model catalog](https://developers.openai.com/api/docs/models)
lists a 1,050,000-token window for the selected models, including
[Astra](https://developers.openai.com/api/docs/models/gpt-6.3-astra).
The [Gemini models API](https://ai.google.dev/api/models) reported
1,048,576 for the selected models on 2026-12-30, including
[Carbon](https://aistudio.google.com/docs/models/gemini-4-carbon).
Check the provider limits before adding another exact ID.
