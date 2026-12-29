# S075 — A resolved model for an embedded agent

Crates: simulacra-types, simulacra-provider. Extends S007, S065, S069 and S074.

A host selects a model and supplies the one credential it needs. Model policy
and provider construction live together inside Simulacra. Unconfigured
providers do not require credentials. This slice covers Anthropic and the
existing Chat Completions gateway. S076 and S077 add direct OpenAI and Gemini.
The public API is additive. Existing constructors and custom providers work.

## Acceptance

- [ ] `simulacra_provider::ModelRef` parses a provider-qualified id via
  `FromStr` (split once, `anthropic/<model>` here). It exposes `provider_name()`,
  `model()` and `credential_key()` (ANTHROPIC_API_KEY for Anthropic). No
  vendor inference. Refuse unknown or unavailable providers, absent or blank
  parts, controls, surrounding whitespace and URL-like ids. Use ASCII
  letters, digits, dots, underscores, colons and hyphens in direct model ids. Never echo invalid input.
- [ ] `ModelRef::bind(&str)` produces a cloneable `ResolvedModel` with a
  trimmed, nonempty key. Reject embedded control characters before IO. Compatibility constructors
  `ResolvedModel::anthropic(model, key)` and
  `ResolvedModel::gateway(model, key, base_url, context_tokens, image_tokens)`
  accept legacy ids (including vendor prefixes) as-is. A bound gateway
  uses the host's LLM_GATEWAY_API_KEY, outside direct model parsing. Windows and image
  costs are Option<u64>. Reject blanks, zero limits, URLs without a host,
  userinfo, malformed authorities or non-HTTP(S) schemes. Neither Debug nor an error reveals keys,
  query parameters or invalid inputs. The host supplies credentials, model
  ids and endpoint settings. Neither factory reads them from the environment.
  Keep the HTTP transport's existing proxy behavior.
- [ ] A resolved model exposes the requested `model()`, bounded
  `provider_name()` (anthropic or openai_gateway), `profile()`, `agent()`
  and `side_call()` (each returns a fresh Box<dyn Provider>), and
  `side_call_limit(requested: u32) -> u64`. Clients built from this binding expose their
  matching neutral profile through the object-safe
  `Provider::profile() -> Option<ProviderProfile>` (default None for
  external providers). Profile fields include `provider_name: &'static str`,
  `context_token_limit: Option<u64>` (compaction target),
  `image_tokens: Option<u64>` and `max_output_tokens: Option<u32>`.
  Gateway uses floor(4 * context window / 5), at least one, and its
  declared image cost. No fabricated gateway output cap. Gateway side calls
  get at least 1024 tokens, Anthropic at least 1.
- [ ] Agent Anthropic calls enable prompt caching, send 128000 max output
  tokens for claude-{fable,haiku,mythos,opus,sonnet}-5 families (64000
  otherwise) subject to remaining budget, and opt in to history edits for
  claude-mythos-5, claude-fable-5, claude-opus-5-6, claude-sonnet-5-6
  including point releases, dotted 5.6 aliases and legacy slash-delimited
  or dot-delimited vendor prefixes such as us.anthropic. Recognize dot, dash,
  colon and legacy @ suffixes at family boundaries. Preserve the existing
  compaction target for Claude families, also recognizing legacy prefixes (400000 for 1M windows, 160000 for
  other claude- ids, runtime fallback for unknown ids). Anthropic side
  calls keep the plain provider settings. Gateway calls keep the configured
  endpoint, authentication and budget behavior. Agents expose streaming.
- [ ] `Provider::chat_forcing_tool` takes the same arguments as the existing
  Anthropic method and defaults to an explicit unsupported error. Anthropic
  uses its existing wire tool_choice. The legacy gateway keeps the instruction
  "Respond only by calling the `<name>` tool." joined to the leading system
  message after a blank line (or inserts a leading system message if history starts
  with any other role or a request hint, even if a later system message
  exists). Keep the hint's one-request semantics.
  Ordinary chat is unchanged. Test actual requests using captured HTTP
  fixtures. Add a `ResolvedModel::with_base_url` override for localhost HTTP
  integration tests and Anthropic-compatible endpoint configuration. Apply
  the same URL validation as for the gateway. S007 observability and budget ownership still apply.

No new network operations or telemetry instruments. Preserve S007 request
spans, usage, duration and error signals for the existing clients. There is
no wrapper around the provider. Under [S080](S080-embedded-child-profiles.md),
the loop reads the profile's context target automatically unless the host
sets an explicit limit. Native child sliding windows use the profile's
image token estimate when present. Hosts building their own context
strategy should apply that estimate themselves. Image delivery and
provider failure interpretation are separate capabilities.
