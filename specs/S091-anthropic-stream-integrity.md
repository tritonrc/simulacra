# S091 — Validate tool identity and usage in Anthropic streams

Crate: simulacra-provider. Extends S089 for the Messages event stream
requested by `chat_stream`. A syntactically complete stream can still
lose a tool call or claim an unmetered success. Validate the reply before
returning it to the agent loop.

## Acceptance

- [ ] Require an explicit unsigned index on every content block start,
  delta and stop, including text. On an open local tool, only accept
  input_json_delta with a string fragment. This prevents an unexpected
  delta from leaving an apparently empty set of arguments.
  A tool ID and name must be nonblank strings.
  Reject reuse of an index that would replace an earlier tool block or
  confuse it with another block. Reject duplicate call IDs. Do not attach
  argument data to the wrong active block or ignore orphan arguments.
  Every block start needs a nonblank string type. Allow typed extension
  blocks, including server_tool_use. Ignore string input_json_delta
  fragments at the open index of a typed extension. They never produce
  a local tool or supply its arguments. Reject those deltas on text,
  thinking and redacted_thinking. A terminal tool_use must include at
  least one completed local tool.
  The entire response fails if a malformed block follows a valid tool.
- [ ] The wire starts a tool with an empty input object, followed by
  any JSON fragments. Do not discard a nonempty initial input and pass
  empty arguments. Reject unsupported start values. Preserve a genuine
  empty object, a fragmented object and multiple distinct tools. A
  missing initial input is safe only with explicit object arguments.
  Preserve the typed failure for broken argument JSON, including
  a nonempty string of whitespace without any JSON value. Never return a
  callable tool with non-object arguments.
- [ ] Require input and output counts before accepting a terminal message.
  Accept explicit zeros and sparse cumulative updates from S089.
  An omitted field preserves an earlier count. A present usage field
  must be an object. A null cache count or null input count in a delta
  also preserves an earlier count. A null initial input or any null
  output count is invalid. Preserve S059 saturating addition
  for sums of valid counters. Never report an unmetered success for
  missing counts. Output reported only in message_start is provisional.
  Require an explicit output count on at least one message_delta,
  retaining the latest such count across sparse later deltas. See the
  [Messages event flow](https://platform.claude.com/docs/en/build-with-claude/streaming).
- [ ] Preserve typed errors before completion, cancellation, refusal,
  cutoff and JSON fallback. Keep buffered requests and decoding unchanged.
  Do not add retry behavior or make requests for validation.

## Observability

Return a bounded provider error on failure. A sink may have seen deltas,
but the caller receives no response and cannot dispatch partial tools.
Follow S007 and S089 for requested identity, failure and duration. Keep
credentials, malformed data and tool arguments out of logs and telemetry.
Do not report a response ID or infer token counts for an invalid stream.
Preserve the existing S010 fields on successful responses. For the
failure itself, report one warning if retryable and one error otherwise.
Keep existing diagnostics about individual blocks, such as missing
thinking signatures. After a 200 SSE response begins, record
one duration per failed stream, including at clean EOF, with the operation,
provider and requested model. Leave failures before streaming unchanged.
