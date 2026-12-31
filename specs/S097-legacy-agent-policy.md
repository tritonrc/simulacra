# S097 — Preserve agent request policy for raw Anthropic settings

Crate: simulacra-provider. Extends S075 and S094. An existing host may
have applied a substring rule to the exact configured agent ID, including
vendor-specific aliases. Preserve that behavior on an explicit migration
path so adopting the neutral interface does not silently change spending
or history handling.

## Acceptance

- [ ] Add `ResolvedModel::anthropic_with_legacy_policy(model, key)`.
  Reuse S075 credential and ID validation, redaction and capabilities,
  and S094 context estimates. Preserve the requested model verbatim.
  A clone with a trusted endpoint override retains the selected policy.
- [ ] For these agents use a 128,000-token output limit when the raw ID
  contains any of `claude-fable-5`, `claude-haiku-5`, `claude-mythos-5`,
  `claude-opus-5` or `claude-sonnet-5`. Otherwise use 64,000.
  The binding, agent profile and actual request must agree.
- [ ] Enable history edits when the raw ID contains `claude-mythos-5`,
  `claude-fable-5`, `claude-opus-5-6` or `claude-sonnet-5-6`.
  Both lists use case-sensitive substring matching with no normalization.
  Keep agent prompt caching. Exercise aliases with underscores, dotted
  versions, vendor prefixes, and negative controls on the wire.
- [ ] Do not change S075 bindings, the S094 context-only option, or
  side-call request policy. Keep these rules in the provider, with no
  host-specific dependencies or environment access.

Keep existing S007 observability, model attribution and privacy. Policy
selection is local and adds no instruments, log fields or API calls.
