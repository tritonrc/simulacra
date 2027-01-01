# S077 — Gemini Interactions for embedded agents

Crate: simulacra-provider. Extends S007, S050, S059, S063, S072 and S075.
Use the native [Gemini Interactions API v1](https://aistudio.google.com/api-reference/interactions-api?api-version=v1)
and [stateless function calls](https://ai.google.dev/gemini-api/docs/function-calling).

## Acceptance

- [ ] The `gemini` feature enables `gemini/<model>`, `GEMINI_API_KEY`
  and the provider label `gemini`. Send JSON to
  `https://generativelanguage.googleapis.com/v1/interactions` or the
  explicit S075 base plus `/v1/interactions`. Use only `x-goog-api-key`.
  Read no ambient configuration. Expose the S075 profile, a side-call
  floor of 1024 and streaming. Check budgets first and set
  generation_config.max_output_tokens from the remaining allowance
  if limited. The provider never charges the budget.
- [ ] Set `store: false`. Send system_instruction and ordered input steps
  including user_input, model_output, function_call and function_result
  with the matching name and call_id. Preserve later system guidance
  as persistent runtime guidance. Only the current request hint is
  temporary. Normalize tool pairs. Send inline
  tool images alongside text with mime_type and data. An image this adapter
  cannot send (including a URL, foreign file or incomplete inline
  source) gets a safe unavailable notice and one warning per image,
  with no file identifier, data or address in diagnostics. Translate registered
  tools to function definitions with parameters. For forced calls use
  generation_config.tool_choice.allowed_tools with mode any and just
  the chosen tool. Do not enable vendor-hosted tools.
- [ ] Map visible text, response id, model and parallel function calls.
  Preserve each thought signature in order and function call ID, name and arguments for
  stateless continuation. No duplicated text, calls, removed calls, or
  private data crossing into public content or another vendor. Rebuild
  plain hydrated history even when native metadata is absent.
- [ ] Logical input includes cached tokens, output includes thoughts
  exactly once. A successful or truncated response needs final totals
  for input and output. Allow partial usage in interim snapshots.
  A safety refusal without counts has no dispatchable response.
  Map completed text to EndTurn, function calls on
  requires_action or completed to ToolUse, incomplete to MaxTokens and
  safety blocks to Refusal. A bad status, failed interaction, malformed
  arguments, duplicate or missing tool id, or missing output cannot
  become success. A completed interaction that holds only thoughts is
  an empty EndTurn: the model chose to say nothing. Never dispatch partial or refused calls.
- [ ] Consume streamed SSE in real time, preserving step indexes and
  signatures across step.start, step.delta and step.stop. Handle text,
  thought_signature, full arguments and arguments_delta. Emit correlated
  tool and text deltas. The interaction.completed event may omit steps
  or include the completed steps. Return one assembled response in
  either case. Use the latest cumulative usage, never sum snapshots.
  Never replace streamed text with conflicting text or lose thought
  signatures and summaries when a terminal snapshot omits them.
  Correlate by index. Reject mismatched kinds, divergent text and
  conflicting signatures. Emit missing text suffixes or complete
  terminal-only text and calls once. An empty arguments delta does
  not invalidate a no-argument call. An absent steps field permits
  completed streamed steps. An explicit empty list supplies no
  output and cannot authorize a call. Ignore unrelated lifecycle
  notifications only. An unknown step payload, missing terminal
  event or in-band error cannot authorize a tool.
- [ ] Reuse native HTTP and instrumentation. Preserve S007 auth,
  rate limit with Retry-After, bad request and server error categories,
  no redirects, no internal retries, bounded secret-safe errors, and
  provider/model-labelled telemetry for streamed, forced and buffered
  calls. Include final usage, finish, duration, cache and error signals.
  For failed interactions and error events, classify known diagnostic
  codes, including rate_limit_exceeded or resource_exhausted as
  throttling, unavailable or internal as server failures,
  invalid_argument as bad request and unauthenticated or
  permission_denied as authentication failures. Accept the final
  component of a code URI or a plain code, ignoring ASCII case.
  Unknown errors stay nonretryable. Never interpret upstream prose.

Test with HTTP fixtures using the same class of tasks as S076. No
account credentials or upstream dependencies in tests.
