# S078 — Tool images for a resolved model

Crates: simulacra-provider, simulacra-types. Extends S007 and S075.
Hosts decide how much data may leave and when to reuse an uploaded file.
The host must check capabilities and budgets before upload and journal
the upload result so replay can reuse it. The upload API has no execution
context and cannot make those decisions for its caller.
Only Simulacra knows how a model receives an image. An inline image must
survive serialization and route changes. An uploaded id is private to
the service which issued it.

## Acceptance

- [ ] Expose `ProviderContentBlock::inline_image(media_type: &str, data: &str)`
  (base64 data) and `ProviderContentBlock::file_image(id: &str)`. Retain the
  existing serialized tool-image shape for journal compatibility and
  context accounting. A host never writes the provider tag or image JSON.
  The Anthropic client accepts both sources. Gateway, direct OpenAI
  and Gemini preserve inline media on their own wire format without
  transmitting file IDs or interpreting private assistant blocks as images.
- [ ] `ResolvedModel::file_store()` returns `Option<ProviderFileStore>`: an
  uploader for an Anthropic binding, None for inline-only bindings. A
  store is cloneable, uses only the binding's key and endpoint, and
  discloses neither in Debug output. Never resolve credentials,
  model names or service origins from process state. Shared HTTP
  transport conventions, including host proxy support, are unchanged.
- [ ] `ProviderFileStore::upload(&self, filename: &str, media_type: &str,
  bytes: Vec<u8>, ttl: Duration)` is async and returns
  `Result<String, ProviderFileError>`. POST multipart to the Anthropic
  base plus /v1/files (keep its path prefix and query exactly as for
  /v1/messages) with x-api-key, anthropic-version 2023-06-01,
  file part with filename, media type and original bytes, and
  expires_in_seconds from the caller (3600 through 7776000, per the
  [Files API](https://platform.claude.com/docs/en/api/files/upload)).
  Accept only a nonempty file id
  on success. Use a 60-second deadline and never follow redirects. No
  automatic retries. Refuse empty or control-bearing file names, invalid media types and
  out-of-range TTLs without sending them or leaking them to logs.
  Quote file names safely. Reject a successful response body larger
  than 64 KiB as MalformedResponse without buffering it in full.
- [ ] Distinguish InvalidInput for rejected file metadata and lifetime
  from Status(u16), Transport and MalformedResponse. Report
  non-2xx as status only. Never include response bodies, filename,
  API key, image data or URL in Debug, Display or telemetry. Keep the
  existing host's operation span and metrics around delivery. In
  Simulacra record a provider upload span, elapsed time and success or
  error with the bounded provider label, no new high-cardinality fields.
  Record invalid_input as the span error type for local validation.

Use loopback HTTP and all adapter feature configurations. No credential
or file cache in global state. A host that cannot upload must not claim
that an image was shown.
