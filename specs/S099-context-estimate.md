# S099 — Estimate history against a bound profile

Crates: simulacra-context and simulacra-runtime. Extends S080.

A host choosing how much stored history to load needs the same message
costs and target as the engine. This lets the host keep relevant dialogue
before the runtime removes whole exchanges. The estimate covers exactly
the supplied messages. It excludes any later additions, wire overhead,
explicit loop override and remaining run budget. It does not predict a
vendor bill or promise that the sliding window will keep a particular row.

## Acceptance

- [ ] In `simulacra_context`, expose
  `estimate_context(profile: ProviderProfile, messages: &[Message]) -> ContextEstimate`
  with public `tokens: u64` and `token_limit: u64`. Use the profile's
  target verbatim when present. Otherwise use a shared
  `DEFAULT_CONTEXT_TOKEN_LIMIT` of 128,000. A provider name or output
  cap cannot select a different target. An empty transcript costs zero.
- [ ] Count the same message contents, tool IDs, names, arguments,
  tool result IDs and native blocks as the sliding window. Use the
  profile's image cost or the strategy default. Verify counts on both
  sides of an actual window boundary. Reuse the existing estimator.
  Saturate an unrepresentable estimate at `u64::MAX`, including
  overflow within a message. Leave the input untouched.
- [ ] The runtime and host share the fallback. Check the returned target
  against the limit delivered to the context strategy on a real profiled
  turn. Include a model name that would select a different limit if the
  provider were unprofiled. Preserve explicit overrides, remaining token
  budgets, unprofiled behavior and journal semantics.

This local calculation takes no credentials and initiates no calls,
logging, telemetry, hooks, journal writes or reservations. Keep S010
turn, chat and usage signals unchanged. Add no model table, tokenizer,
provider dependency, host policy or configuration.
