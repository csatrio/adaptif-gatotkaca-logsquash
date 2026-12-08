# docs/

The index of this repository's documents. How they are kept: `AGENTS.md`, "Docs". Documents that live at the root are
indexed here where they are.

| Document | Holds |
|---|---|
| [DESIGN.md](../DESIGN.md) | the design as built (section 16: locks, file systems and async, 0.4.0), the measurements, version plans (section 15: planned, not built), and the decision log (section 8) |
| [QA.md](../QA.md) | the options behind decisions 29 to 59 (answered; kept as a record) |
| [GOTCHAS.md](GOTCHAS.md) | crashes, hangs and traps, with the invariants that prevent them |
| [TODO.md](TODO.md) | work left for a later session, with where it would start: speed work not done, and the platforms that ran the checks |
| [.claude/plans/](../.claude/plans/) | one file per piece of agreed work: what the user decided, the design handed to the implementor, and what each phase changed (kept after the work) |
| [run/](run/) | one folder per unattended relay run: its runner (`run.sh`), prompts, the answers given before it and its `REPORT.md` for the user; `run/lock-free-completion/` builds `.claude/plans/lock-free-completion.md`; `run/optimization/` holds the specifications of 0.5.0 (speed, cache options, the packed layout), its task list and its report |
| [README.md](../README.md) | the human overview of the crate: features, usage, recipes, options, benchmarks, limits |
| [AGENTS.md](../AGENTS.md) | the instructions for coding agents: writing code with the crate (published with it), and changing this repository (`CLAUDE.md` imports it); the usage guide is `README.md` |
| [CHANGELOG.md](../CHANGELOG.md) | changes by release |
