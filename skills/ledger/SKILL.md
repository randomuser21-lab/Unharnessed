---
name: ledger
description: Use this to record durable decisions, ruled-out approaches, invariants and exact strings for a long, multi-step task, or to inspect them after a compaction or a resume.
---

Every call is **async** — always `await` it (e.g. `await ledger.decide(...)`).
A compaction summarises the conversation; it cannot recover what was never
said out loud. The ledger holds what must survive verbatim: decisions *and
their reasons*, approaches already ruled out, invariants, exact error strings,
paths and ids. It lives in the session on the host, so it survives compaction,
`--resume` and a branch cut. Every call returns the full ledger (`entries`:
`id`, `kind`, `text`).

```python
await ledger.list()
await ledger.add("decision", "Use the v2 API - v1 fails above 8k tokens")
await ledger.decide("Use the v2 API - v1 fails above 8k tokens")
await ledger.rule_out("JSON round-trip", "loses Decimal, see test_inventory.py:42")
await ledger.constrain("Tests must pass without network access")
await ledger.exact("ValueError: empty SKU")
await ledger.open_question("Does the cache need a TTL?")
await ledger.artifact("Commit a1b2c3d holds the migration")
await ledger.remove(1)
await ledger.clear()
```

Use it when a decision would be expensive to re-derive, when an approach has
just been ruled out, or when an exact string must not be paraphrased. Write
the note as soon as you have the evidence, in the same cell as the work that
produced it; do not postpone it to a later turn. Read `await ledger.list()`
after a compaction or a resume instead of trusting the summary's copy.

Do not use it as a todo list (that is `todo`), and do not use it for user
preferences that outlive the task. At most 24 notes of 300 characters each:
record the conclusion and the reason, not the whole investigation.
