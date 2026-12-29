# S087 — Keep child provider diagnostics private

Crate: simulacra-runtime. Extends S009, S010, S060, S079 and S086.

A model error returned to the host may retain upstream text for diagnosis.
A different model can receive the child's result, so keep that text out
of both automatic restart signals and the strings shown to a parent.
A restart requested directly by a host through handle_failure takes a
caller-supplied reason and keeps the S009 contract.

## Acceptance

- [ ] For each automatic restart after a child execution error, retain
  the WARN event, agent name, restart strategy and retry count. The only
  error detail is S060's error_category, exactly provider, acp_runtime or
  runtime according to the typed outer boundary. Never log the raw error,
  provider message, credentials or task text. Check all three categories
  with private sentinels through actual supervisor retries.
- [ ] A typed provider failure, including one wrapped in AcpChildRuntime,
  reaches the parent's child terminal result as the safe S079
  provider_failure display. Use that same safe description in the
  ChildFinished activity's exit reason and when a direct child fails
  immediately. Keep the activity and immediate-failure prefixes. Replace
  the entire provider diagnostic including any typed ACP wrappers. The
  terminal message is exactly the S079 description. This supersedes the
  old S060 fixture expectation that a joined tool exposes a provider's raw
  error string as proof that the call ran. Prove the call by its count.
  Keep non-provider error messages, including ACP errors with no typed
  provider source. Never infer an error class by parsing a rendered message.
- [ ] Preserve restart limits, terminal status and original typed errors
  at TaskFactory::after_spawn. RetryOnce and RetryTwiceThenFail must
  perform at most one and two retries. A success on retry still reaches
  the original caller. Keep LetCrash, SnapshotAndFail, cancellation,
  journal and budget settlement behavior unchanged. Exercise both the
  actor and direct paths.

The retry event lives under existing supervisor instrumentation. Keep
the category off metric labels. No changes to adapters or the manual
failure handler. Exercise the real child lifecycle and verify the
resulting signals with Aniani.
