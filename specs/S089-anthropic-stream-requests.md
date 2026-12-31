# S089 — Request streaming when a bound Anthropic agent streams

Crate: simulacra-provider. Extends S007, S050 and S065.
[Messages streaming](https://platform.claude.com/docs/en/build-with-claude/streaming)
is opt-in. Opening the HTTP response as a stream alone leaves the provider
free to return the entire reply at once.

## Acceptance

- [ ] Send the JSON boolean `stream: true` on an Anthropic `chat_stream`
  request. Verify the actual wire body through the bound agent. Test
  a response containing text deltas and a complete reply. A fixture
  returning events regardless of what was requested can mask this bug.
- [ ] Keep the buffered paths unchanged. Neither `chat` nor
  `chat_forcing_tool` should set the streaming flag. Preserve the user's
  selected model, tools, forced choice and budgets. Preserve cache
  settings and marked-prefix breakpoints on streamed requests.
- [ ] Keep the existing JSON reply fallback when a streaming request
  receives a buffered response. Preserve the count and order of text
  events, usage, finish reason, errors and the current telemetry contract.
  Never log the credential or request body.
- [ ] An opted-in SSE reply requires a message start, a final stop
  reason and a terminal `message_stop`. If EOF arrives first, return
  a bounded provider error. No partial reply or tool call is returned.
  A sink may have already seen deltas. Preserve typed in-stream errors
  after partial text, including an overload. Send one request.
- [ ] Assemble streamed tool arguments across deltas. Check final
  arguments, usage, finish reason and the model from `message_start`
  through a bound agent. When the service omits the model, use the
  requested model. Keep the requested model as the telemetry identity.
- [ ] Finish the opted-in stream at a valid `message_stop`. Do not
  wait for the underlying HTTP body to close or accept later events.
  A terminal tool request must have closed all tool blocks. Preserve
  existing refusal and output cutoff behavior. Ignore empty SSE data
  keepalives, including on the buffered SSE compatibility path.
- [ ] SSE usage counters are cumulative. Keep the latest supplied
  value for each counter and retain omitted values. Count cached reads
  and writes once in logical input. A usage-only delta preserves the
  preceding stop reason.

No new public setting, credential, fallback route, retry or telemetry
field is needed. Buffered requests and JSON decoding stay unchanged.
