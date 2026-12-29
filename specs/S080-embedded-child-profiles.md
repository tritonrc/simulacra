# S080 — Each embedded loop uses its own model profile

Crates: simulacra-runtime, simulacra-provider, and the CLI/server where
they match the runtime's provider selection. Extends S070, S071 and S075.

## Acceptance

- [ ] Every live LLM after-hook on a profiled provider carries the bounded
  profile identity as `request_provider`, next to the existing
  `request_model`. Use the actual selected provider and requested model
  independent of any returned model, text, or user input. Preserve
  request_complete, normalized usage and the existing unprofiled contract.
  Omit request_provider on replay. A replay is not a call to the live
  provider, and old journals do not attribute replies to a provider.
  Allow a host to recover a static provider label via a public bounded
  `simulacra_provider::provider_label(&str) -> Option<&'static str>`,
  including openai_gateway separately from openai. No credentials in
  hook contexts or new unbounded metric attributes.
- [ ] An explicit context_token_limit wins, then the provider profile
  target, then the existing model fallback for an unprofiled provider.
  A profiled provider with no target uses the conservative 128000
  fallback independent of other providers' family names. Preserve
  compaction at the lesser of the remaining run budget and the context
  limit, including an unlimited budget. Native child sliding windows use
  their own provider's image estimate when supplied, else the existing default. Use one source of
  truth for the legacy Claude compaction policy and profiled targets.
- [ ] Support an explicit `ProviderKind::Configured` for a host selecting
  a native provider through ChildProviderFactory per SpawnConfig. Fail
  closed without a factory. Resolve each child's placement and configured
  model independently, including simultaneous siblings using the same
  bare model. No environment fallback or credential sharing. The host
  must not designate a dummy vendor. CLI/server built-in providers and
  ACP keep existing behavior, with no new ambient config.
- [ ] Exercise a native spawn through the real factory, covering child
  context and after-hook identity, budget/cancellation and capability
  enforcement. No new calls during replay. Preserve the existing
  request, child, journal and tool spans, logs and metrics. No change
  to approvals, tool grants, Deny handling or history hydration.

## Replaying older journals

The loop compacts history before comparing each request with its journal
entry. Replay diverges if the model or post-compaction message count
differs from the recording.

Upgrading Simulacra can change the implicit target even with the same
provider and model. For example, with `context_token_limit: None`, the
old loop used 128,000 tokens for `us.anthropic.claude-opus-5-6`. The
Anthropic profile recognizes the vendor prefix and selects 400,000.

When upgrading or changing profiles, set
`AgentLoopConfig.context_token_limit` to the original target for replay
(`Some(128_000)` in this example). Keep the original compaction strategy
and image token estimate.
