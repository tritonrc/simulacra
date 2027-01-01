# S105 — Request OpenAI Daybreak Blue and record the program used

Scope is `simulacra-provider`. Extends S076. OpenAI grants reduced
cyber refusals per request, through `access_programs`. Without the
field the OpenAI project's default applies, so a host cannot know what
it will get. Each Responses reply names the program that served it.

## Acceptance

- [ ] `ResolvedModel::with_daybreak_blue` succeeds on a direct OpenAI
  Responses binding. Every request from it, agent or side call,
  buffered, forced or streamed, sends
  `"access_programs":{"cyber":"daybreak_blue"}`. The setting survives
  `with_base_url` in either order. Anthropic, Gemini and Chat
  Completions gateway bindings return
  `ModelError::UnsupportedAccessProgram`.
- [ ] A binding without the setting sends no `access_programs` field,
  and the rest of every request body is unchanged. Bindings that differ
  only in this setting are not equal.
- [ ] The chat span records `access_programs.cyber` from a successful
  reply as `openai.response.cyber_access_program`, whether or not the
  binding asked for it. Record `standard` and `daybreak_blue` verbatim,
  any other string as `other` and never its text. Record nothing for a
  missing or non-string value. None of these fail the reply.
- [ ] HTTP 400 `unsupported_access_program` says that the model does
  not support Daybreak Blue. HTTP 403 `access_program_not_enabled` says
  that the OpenAI project is not approved for it. Both keep their
  existing `ProviderError` class and use this crate's own words, never
  upstream prose. Other rejections, including either code at another
  status, keep their existing text.

There is no list of supporting models, which the host decides, no other
program and no new `ProviderResponse` field. Use local HTTP fixtures;
no API credentials or network access to OpenAI are needed.
