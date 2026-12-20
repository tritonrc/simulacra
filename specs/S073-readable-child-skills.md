# S073 — Advertise skills a native child can read

**Status** Active. **Crate** `simulacra-runtime`.

In dev, reviewers restricted to artifact paths were offered `Skill`.
All seven attempts to load the listed skills failed. The same skills
loaded with read access. S017 reads the body through `AgentCell`, so a
name grant alone cannot make the skill available.

- [ ] A native child with no readable skill bodies has no `Skill` tool.
  Other allowed tools still work. Preserve S060 discovery and startup
  validation, including errors for configured names that do not exist.
- [ ] With a partial read grant, offer only invocable skills whose
  actual `SKILL.md` path passes the effective child read check. Keep
  catalog order and name restrictions. A permitted skill loads through
  the usual tool and an omitted name cannot be used to fetch its body.
  Check the host-supplied shelf and the placement default.

Keep existing file and skill checks at invocation, private discovery,
MCP configuration validation, root behavior and ACP delivery. Grant
no additional paths. Use the existing child, tool and journal telemetry.
