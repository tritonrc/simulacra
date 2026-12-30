# S098 — Bound stop reasons in diagnostics

Crates: simulacra-types, simulacra-provider, simulacra-runtime.
Extends S010. A provider or gateway can echo private input in a stop
reason. Limiting the length and character set still leaves recognizable
tokens in a trace. Hosts need one label vocabulary for this field.

## Acceptance

- [ ] Expose `FinishReason::telemetry_label(&self) -> &'static str`.
  Preserve the canonical labels for EndTurn, ToolUse, MaxTokens,
  StopSequence and Refusal. For Other retain only the exact public codes
  `pause_turn`, `model_context_window_exceeded`, `function_call` and
  `missing`. All other strings use `other`, including near misses and
  names that imitate typed variants. Leave `as_raw()`, equality and
  serialization unchanged.
- [ ] Wherever a provider records `gen_ai.response.finish_reasons`,
  use the safe label in the existing JSON array. Cover buffered and
  streaming Messages with a private marker. A successful caller must
  still receive the original parsed Other value and token counts.
  Preserve existing known-code diagnostics, span and metric counts.
- [ ] When Messages drops a complete or incomplete tool call, preserve the
  warning using the same safe finish label. Do not include the private
  stop value or tool arguments. Exercise both warning paths.
- [ ] If the runtime drops a proposed tool call because the finish reason
  is not ToolUse, the warning must not include the private stop value.
  Keep the warning and a useful reason. Exercise the real turn path.
  Return the original finish reason and preserve it in the journal.
  Do not run the tool or log its arguments.

This concerns stop reasons only. Do not change wire parsing, tool policy,
response IDs, model names, retry, billing or the journal format. Keep
the independent provider feature builds working.
