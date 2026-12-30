# S095 — Settle a child's verified token use on failure

Crate: simulacra-runtime. Amends the token source in S018 §30.
S018 requires actual child usage to reach
the immediate parent. S093 charges a rejected reply to the running
child's shared account. A provider error returns no loop output. A
governance kill can return an output that omits the rejected reply.

## Acceptance

- [ ] When the supervisor settles an accepted reservation, preserve
  verified token consumption from its authoritative child budget even
  on failure or a governance kill. Include only the increase from that
  reservation's opening balance. Do not use a requested limit, infer a
  charge from the error type, count cache subsets twice, or add a second
  charge for tokens also reported in the output. Preserve ordinary
  output accounting for factories that never touch the shared account.
  Include descendants already settled into the shared account alongside
  the native child's own reported usage.
- [ ] Settle once, before terminal delivery. Cover actor and direct
  supervision including an immediate failure. Preserve concurrent charges,
  saturating token arithmetic, rejection before admission, and release
  of unused reservations. A subsequent sibling can reserve exactly the
  remaining allowance. A zero parent limit still admits work and counts
  tokens. No double charge when a child is joined or queried.
- [ ] Keep restart policy unchanged. If the initial attempt uses the
  shared account and the supervisor restarts through the existing
  value-only factory, its verified consumption and the later successful
  output represent different calls. Preserve both. Value-only failures
  supply no counts. Never retry a child merely to compute usage.

## Scope and signals

Only the token dimension of supervisor settlement changes. Keep cost,
turn, subagent and other counters, authority, cancellation, journal
and child error semantics unchanged. Preserve the S009 and S093 signals.
Verify against the same native children, observer calls, journal entries
and exported usage before and after. Settlement emits no provider events
or extra charges to the host usage observer.

Settlement updates the immediate parent once. A descendant that finishes
after that settlement can still charge its own parent. The supervisor
does not reopen a settled reservation to propagate a late charge further.
Native child loops record their own usage in the shared account. A custom
factory that ignores the account while spawning descendants cannot
distinguish disjoint usage from overlap. For that initial attempt the
higher of the shared delta and the returned total is counted.
