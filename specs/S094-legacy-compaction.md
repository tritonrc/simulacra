# S094 — Preserve context targets when migrating raw model settings

Crate: simulacra-provider. Extends S075 and S080. A host migrating
unqualified Anthropic configuration to a binding may have existing
journals or spend limits tied to the old automatic context policy.

## Acceptance

- [ ] Offer `ResolvedModel::anthropic_with_legacy_context(model, key)`.
  Keep the S075 compatibility constructor and ModelRef unchanged.
  Match the legacy unprofiled runtime using the existing
  `legacy_context_limit` policy. A missing target means the S080
  conservative 128,000 fallback. This applies to both the binding and
  its fresh clients, including a clone with an endpoint override.
- [ ] Keep vendor prefixes on the wire. A legacy
  `vendor/claude-sonnet-5-5` or `us.anthropic.claude-opus-5-6`
  uses the fallback. Its ordinary S075 binding still has a 400,000
  target. Cover bare names, unusual suffixes, unknown names and
  explicit `[1m]` context. Keep the old automatic context decision
  separate from output caps, caching and history editing.
- [ ] Do not alter the selected credentials, capabilities, model, output
  limit, endpoint, history edits, tools, streaming, file capability or
  side-call behavior. Reuse S075 validation. Never expose a key in
  diagnostics. Hosts do not implement their own family table.

Preserve S007 signals and existing profile labels. This selects a
context policy locally. No additional calls, metrics, log fields or
settings are needed.
