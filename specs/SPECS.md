# Spec Index

| Spec | Title | Status | Crate(s) |
|------|-------|--------|----------|
| [S001](S001-vfs.md) | Virtual Filesystem | Active | `simulacra-vfs` |
| [S002](S002-shell.md) | Shell Emulator | Active | `simulacra-shell` |
| [S003](S003-quickjs.md) | QuickJS Runtime | Active | `simulacra-quickjs` |
| [S004](S004-capability.md) | Capability Tokens | Active | `simulacra-sandbox`, `simulacra-runtime` |
| [S005](S005-journal.md) | Journal | Active | `simulacra-runtime` |
| [S006](S006-budget.md) | Resource Budgets | Active | `simulacra-types`, `simulacra-runtime` |
| [S007](S007-provider.md) | Provider Trait | Active | `simulacra-provider` |
| [S008](S008-mcp.md) | MCP Integration | Active | `simulacra-runtime` |
| [S009](S009-supervisor.md) | Agent Supervisor | Active | `simulacra-runtime` |
| [S010](S010-otel.md) | Observability Conventions | Reference | All crates |
| [S011](S011-sandbox-composition.md) | Sandbox Composition (Proxy Layer) | Active | `simulacra-sandbox` |
| [S012](S012-builtin-tools.md) | Built-in Tools | Active | `simulacra-tool` |
| [S013](S013-cli.md) | CLI (simulacra-cli) | Active | `simulacra-cli` |
| [S014](S014-esm-modules.md) | ESM Module Support | Draft | `simulacra-quickjs` |
| [S015](S015-interactive.md) | Interactive Mode | Active | `simulacra-cli` |
| [S016](S016-native-modules.md) | Native Modules | Active | `simulacra-quickjs` |
| [S017](S017-skills.md) | Skills | Active | `simulacra-cli`, `simulacra-runtime`, `simulacra-tool`, `simulacra-types`, `simulacra-vfs` |
| [S018](S018-interactive-subagents.md) | Interactive Sub-agents | Active | `simulacra-cli`, `simulacra-runtime` |
| [S019](S019-activity-events.md) | Activity Events | Active | `simulacra-cli`, `simulacra-runtime`, `simulacra-types` |
| [S020](S020-vfs-host-mounts.md) | VFS Host Mounts | Active | `simulacra-vfs`, `simulacra-config`, `simulacra-cli` |
| [S021](S021-fetch.md) | WHATWG-aligned Fetch API & HTTP control plane | Active | `simulacra-http`, `simulacra-fetch`, `simulacra-sandbox`, `simulacra-quickjs` |
| [S022](S022-shell-http.md) | Shell HTTP Builtins (curl/wget) | Active | `simulacra-shell`, `simulacra-sandbox` |
| [S023](S023-generic-subagents.md) | Generic sub-agent spawning with runtime-defined system prompts and tiers | Active | `simulacra-runtime` |
| [S049](S049-agent-turn-runtime.md) | Agent Turn Runtime Foundation | Active | `simulacra-runtime` |
| [S050](S050-agent-streaming-runtime.md) | Agent Streaming Runtime | Active | `simulacra-types`, `simulacra-provider`, `simulacra-runtime` |
| [S051](S051-agent-hitl-resume-runtime.md) | Agent HITL Resume Runtime | Active | `simulacra-runtime`, `simulacra-server` |
| [S052](S052-workflow-runtime.md) | Workflow Runtime | Active | `simulacra-types`, `simulacra-runtime`, `simulacra-workflow`, `simulacra-server` |
| [S054](S054-child-agent-orchestration.md) | Child Agent Orchestration | Active | `simulacra-cli`, `simulacra-runtime`, `simulacra-server` |
| [S056](S056-acp-child-agents.md) | ACP Child Agents | Active | `simulacra-config`, `simulacra-runtime`, `simulacra-cli`, `simulacra-server` |
| [S057](S057-skill-activated-mcp-catalogs.md) | Skill-Activated MCP Catalogs | Active | `simulacra-config`, `simulacra-cli`, `simulacra-runtime`, `simulacra-tool`, `simulacra-mcp`, `simulacra-types` |
| [S061](S061-path-shaped-child-ids.md) | Path-Shaped Child Ids from `task_name` | Active | `simulacra-runtime` |
| [S063](S063-tool-result-provider-content.md) | Provider Content Blocks on Tool Results | Active | `simulacra-types`, `simulacra-tool`, `simulacra-runtime`, `simulacra-provider` |
| [S064](S064-cell-fetch-hardening.md) | Cell fetch hardening: per-hop redirect authorization, https-only, prefetch walk deadline | Active — implemented on `js-cell-fetch-hardening` | `simulacra-http`, `simulacra-sandbox`, `simulacra-quickjs` |
| [S065](S065-anthropic-prompt-caching.md) | Anthropic Automatic Prompt Caching | Active — implemented | `simulacra-provider` |
| [S066](S066-async-tool-call-hooks.md) | A Rust Hook May Await on a Tool Call | Active | `simulacra-hooks`, `simulacra-tool` |
| [S067](S067-amend-tool-definition.md) | A Host May Amend a Registered Tool's Definition | Active | `simulacra-tool` |
| [S068](S068-cancelled-loop-starts-no-tool.md) | A Cancelled Loop Starts No Tool Call | Active | `simulacra-runtime` |
| [S069](S069-anthropic-edited-history.md) | Anthropic Requests From a Host That Edits History | Active — implemented | `simulacra-provider` |
| [S070](S070-native-child-context.md) | Native child context follows the token budget | Active | `simulacra-runtime` |
| [S071](S071-request-completeness.md) | Report request completeness to model after-hooks | Active | `simulacra-runtime`, `simulacra-types` |
| [S072](S072-llm-hook-feedback.md) | Request hints and tool call denials from LLM hooks | Active | `simulacra-hooks`, `simulacra-runtime` |
| [S073](S073-readable-child-skills.md) | Advertise skills a native child can read | Active | `simulacra-runtime` |
| [S074](S074-hints-keep-the-prompt-cache.md) | Request hints keep the prompt cache | Active | `simulacra-types`, `simulacra-runtime`, `simulacra-provider` |
| [S075](S075-resolved-models.md) | A resolved model for an embedded agent | Active | `simulacra-types`, `simulacra-provider` |
| [S076](S076-openai-responses.md) | OpenAI Responses for embedded agents | Active | `simulacra-provider` |
| [S077](S077-gemini-interactions.md) | Gemini Interactions for embedded agents | Active | `simulacra-provider` |
| [S078](S078-tool-images.md) | Tool images for a resolved model | Active | `simulacra-provider`, `simulacra-types` |
| [S079](S079-provider-failures.md) | Actionable failures at the provider boundary | Active | `simulacra-provider`, `simulacra-types` |
| [S080](S080-embedded-child-profiles.md) | Each embedded loop uses its own model profile | Active | `simulacra-runtime`, `simulacra-provider`, `simulacra-cli`, `simulacra-server` |
| [S081](S081-native-tool-names.md) | Native wire names preserve registered tool identity | Active | `simulacra-provider` |
| [S082](S082-edited-history.md) | Omit stale OpenAI metadata after text edits | Active | `simulacra-provider` |
| [S083](S083-native-request-limits.md) | Bound individual requests within a multi-turn budget | Active | `simulacra-provider` |
| [S084](S084-gemini-boundaries.md) | Preserve Gemini text at tool cutoffs and validate wire inputs | Active | `simulacra-provider` |
| [S085](S085-output-cutoff.md) | Report an output cutoff as an incomplete run | Active | `simulacra-runtime` |
| [S086](S086-provider-error-logs.md) | Keep rejected request details out of provider telemetry | Active | `simulacra-provider` |
| [S087](S087-restart-diagnostics.md) | Keep child provider diagnostics private | Active | `simulacra-runtime` |
| [S088](S088-native-response-privacy.md) | Keep native response metadata out of telemetry | Active | `simulacra-provider` |
| [S089](S089-anthropic-stream-requests.md) | Request streaming when a bound Anthropic agent streams | Active | `simulacra-provider` |
| [S090](S090-provider-feature-tests.md) | Test provider features independently | Active | `simulacra-provider` |
| [S091](S091-anthropic-stream-integrity.md) | Validate tool identity and usage in Anthropic streams | Active | `simulacra-provider` |
| [S092](S092-rejected-response-usage.md) | Carry verified usage out of a rejected model reply | Active | `simulacra-provider`, `simulacra-types` |
| [S093](S093-account-rejected-replies.md) | Account for rejected replies without dispatching them | Active | `simulacra-runtime`, `simulacra-hooks` |
| [S094](S094-legacy-compaction.md) | Preserve context targets when migrating raw model settings | Active | `simulacra-provider` |
| [S095](S095-child-token-settlement.md) | Settle a child's verified token use on failure | Active | `simulacra-runtime` |
| [S096](S096-gateway-account-limits.md) | Recognize explicit account limits on gateway HTTP 429s | Active | `simulacra-provider` |
| [S097](S097-legacy-agent-policy.md) | Preserve request policy for raw Anthropic agent settings | Active | `simulacra-provider` |
| [S098](S098-stop-reason-diagnostics.md) | Bound stop reasons in diagnostics | Active | `simulacra-types`, `simulacra-provider`, `simulacra-runtime` |
| [S099](S099-context-estimate.md) | Estimate history against a bound profile | Active | `simulacra-context`, `simulacra-runtime` |
| [S100](S100-responses-cache-writes.md) | Account for writes to the OpenAI prompt cache | Active | `simulacra-provider` |
| [S101](S101-stateless-interactions.md) | Accept stateless Gemini replies without an interaction ID | Active | `simulacra-provider` |
| [S102](S102-native-history-window.md) | Preserve long shared prefixes on verified native models | Active | `simulacra-provider` |
| [S103](S103-cache-boundaries.md) | Keep reusable history eligible when a wake changes | Active | `simulacra-provider` |
| [S104](S104-empty-cache-boundaries.md) | Preserve a cache boundary across an omitted assistant reply | Active | `simulacra-provider` |
| [S105](S105-daybreak-blue.md) | Request OpenAI Daybreak Blue and record the program used | Active | `simulacra-provider` |
