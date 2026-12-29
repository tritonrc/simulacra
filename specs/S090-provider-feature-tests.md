# S090 — Test provider features independently

Crate: simulacra-provider. Test-only follow-up to S075, S076 and S077.

A host can enable any subset of the existing `anthropic`, `openai` and
`gemini` Cargo features. Its test build must use the same set.

- [ ] With any direct provider enabled, a supported reference parses,
  binds and reports the selected identity and credential name. A reference
  to a disabled provider fails locally. Check all three selections in each
  such build without using real credentials or contacting a hosted API.
- [ ] Run the crate tests for every feature combination. Tests for a
  disabled adapter do not import or construct it. Retain the applicable
  generic tests, including when no adapters are enabled. With default
  features, preserve the entire existing test set and assertions.

Use `cargo test --locked -p simulacra-provider --no-default-features` and
repeat with `--features` for the seven nonempty subsets. Also check the
default build. Compare executed test names against the parent with all
features. Keep runtime code, available features, defaults and build
dependencies unchanged.
