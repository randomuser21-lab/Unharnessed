---
name: todo
description: Use this to plan and track a long, multi-step task with a persistent todo list, or to inspect the current plan.
---

The list lives in the session on the host, so it survives compaction and a
session resume. Every call returns the whole list (`items`: `id`, `text`,
`status` — `pending`/`in_progress`/`done`) plus `goal` (the current goal's
objective and status, or `null`).

```python
await todo.list()
await todo.add("inspect the failing test")           # new item, pending
await todo.update(1, status="in_progress")           # mark work as started
await todo.update(1, text="clearer step", status="done")
await todo.complete(1)                               # shortcut for status="done"
await todo.remove(1)
await todo.clear()                                   # start a new plan
```

Use it when the work has several dependent steps and would be hard to hold in
your head: sketch the steps once with `add`, mark one `in_progress` while you
work on it, then `complete` it and move to the next. Read `list()` after a
compaction or a resume instead of assuming the plan is gone. Do not use it for
trivial or single-step tasks, and do not put large text in items: at most 50
items of 500 characters each. Do not call `goal.complete()` just because the
todo list is finished — the goal's own rules still apply.
