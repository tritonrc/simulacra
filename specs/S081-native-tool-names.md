# S081 — Native wire names preserve registered tool identity

Crate: simulacra-provider. Extends S076 and S077.
A connector can register a qualified tool whose name exceeds 64 bytes
or includes punctuation. The host must not learn each wire alphabet,
and a transformed name must not grant access to another tool.

## Acceptance

- [ ] On direct Responses and Interactions calls, provide a deterministic
  and collision-free name for every registered function and history
  call within a request. Use a portable subset on the wire: start with
  an ASCII letter or underscore, then ASCII letters, digits, dashes
  and underscores, at most 64 bytes. Keep already portable names
  unchanged. An ordinary name that looks like an alias stays distinct.
  Similar dotted names, long names sharing a prefix and unicode do
  not collide. Keep the schema, tool descriptions and arguments.
- [ ] Reject duplicate function definitions and a forced name missing from
  the offered set before transport. Return a non-retryable BadRequest
  without echoing the names. Keep the error span and log. Do not record
  HTTP duration or tokens for a local rejection.
- [ ] Apply the same mapping to a named forced call, history and tool
  results that carry names. Map returned wire names, including streaming
  deltas, back to their exact registered names before the host sees them.
  Keep call IDs and arguments intact. Exercise a second turn and a
  buffered and streamed response for both adapters over loopback.
- [ ] No new registry, cross-request state or implicit authorization.
  Never guess the original name of a tool from a prefix. Unknown names
  must not turn into known tools through decoding. Reject any terminal
  call to a function outside the current request's offered set before
  recording tool events. Keep unknown names out of deltas, errors, logs,
  metrics and spans, including on forced calls. Tool permission checks
  and journal replay keep using the host names. Legacy Chat Completions
  and Anthropic wire behavior do not change.

- [ ] When a decoded reply contains an unoffered call, keep its validated
  input and output token counts on the S007 span and token histograms
  exactly once. Record a failed attempt without tool events or response
  metadata. This applies to streamed and buffered calls. Never infer usage
  from malformed or unfinished replies.

Like other non-retryable protocol errors, this failure returns no
ProviderResponse. A host that accounts only successful replies cannot
include this usage in its own ledger. The provider does not mutate the
run budget (S076, S077). Operators can see the usage in S007 telemetry.

Use the existing S007 call telemetry. This is a reversible part of native
serialization. Do not emit tool names, arguments or alias tables as new
metric labels or logs.
