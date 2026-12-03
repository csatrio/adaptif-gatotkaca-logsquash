Asked 2026-12-03, before the run. Every node receives this file whole.

| # | Question | Answer |
|---|---|---|
| D1 | Permission mode of the sessions (bypassPermissions, acceptEdits, auto) | bypassPermissions (the user chose it) |
| D2 | May a node use sudo? | No. `sudo -n` asks for a password on this machine and nothing in the work needs it |
| D3 | Commit, merge, push: which of them may the relay do? | Commit only, on the branch `lock-free-completion` (made from master in this folder). No merge, no push, no tag, no publish, no change of master |
| D4 | How far may the speed work go? | Internal only: no public API change, no format change on disk. Each change is kept only if its named benchmark on this machine shows it faster and `just verify`, `just miri` and `just loom` pass; otherwise it is reverted (the keep rule K of the plan) |
| D5 | Models | Sonnet builds, Opus judges, the measurement node starts on Haiku. No supervisor node: the plan is the brief |
| D6 | Version and release | Not the relay's: `Cargo.toml` stays 0.4.0, changes go under `## Unreleased` in `CHANGELOG.md` (decided in the plan, D2; the user may overrule) |
| D7 | When the work hits a choice the plan does not settle: | The option that changes least and keeps every answer above |

The plan, which is the specification of every unit: `.claude/plans/lock-free-completion.md`. Where it and this file
disagree, this file wins.

Deciding unattended: take the option that changes least and keeps every answer above; record it as "decided
unattended" with its reason. What could only be done by reversing an answer is left undone and listed "for the user".
