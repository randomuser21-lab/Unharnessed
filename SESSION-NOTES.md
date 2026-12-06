# How we worked this session

Untracked note. Not part of the project.

## The pattern

- One worker = one worktree = one bug. Never two fixes in the same tree.
- Audit waves first, read-only: no build, no file written, `file:line` + severity + fix idea.
- Then a fix wave: one worker per site, each with a measured before/after.
- Merge in order, `git merge --no-ff`, resolve conflicts by hand, then one workspace check.
- Delete the worktree and the branch right after the merge. `main` is the only branch.
- Never `mx worker restart` on failure: send `continue` and let the worker resume.
- Refill a slot as soon as a worker reports, so the wave never shrinks.

## What made it work

- Every claim carried a number and a way to replay it. No "should be faster".
- Workers were told what not to touch, explicitly, in every task.
- Verification was always the cheapest check that covers the change: one crate, its tests,
  its callers. Never the whole suite mid-flight.
- A pre-existing failure was reported as pre-existing, proven by running it on the base
  commit, and left alone.
- The repo rules were treated as constraints, not suggestions: debug only for agents,
  `release-full` for the shipped binary, no unit test written just to cover new code.

## Numbers worth remembering

- ~1.5 GB of peak RSS avoided, 8 unbounded buffers turned into constants.
- 4 O(N²) sites brought to O(N); the worst was 230.7 ms -> 1.17 µs.
- ~32 % of one core recovered permanently, 478 wakeups/s and 164 polls/s removed.
- 33 131 lines of dead provider code deleted, one crate folded away.

## What I would keep

The discipline of "measure, then claim". A fix without a number is a guess.