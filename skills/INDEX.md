# Skills in this repository

Pages of guidance inlined into a prompt (`@skills/<path>.md`). Copies from the gatotkaca skills academy: see
[SELECTION.md](SELECTION.md). A page under `general/` and the page at the same path under a language
folder are one lens: inline both.

| Group | Page | Use when |
|---|---|---|
| core | [general/architecture-critic.md](general/architecture-critic.md) | a design, plan or restructuring needs a skeptical read |
| core | [general/code-reviewer.md](general/code-reviewer.md) | code was written or changed: bugs and the project's rules |
| core | [general/code-simplifier.md](general/code-simplifier.md) | working code should be made clearer without changing behaviour |
| core | [general/pr-test-analyzer.md](general/pr-test-analyzer.md) | a change comes with tests, or should |
| core | [general/principal-architect.md](general/principal-architect.md) | a design is handed to someone else to implement |
| core | [general/silent-failure-hunter.md](general/silent-failure-hunter.md) | code handles errors, falls back, retries or defaults |
| core | [rust/code-reviewer.md](rust/code-reviewer.md) | Rust code changed: bugs that compile and pass clippy |
| core | [rust/code-simplifier.md](rust/code-simplifier.md) | working Rust should read clearer without changing behaviour |
| core | [rust/pr-test-analyzer.md](rust/pr-test-analyzer.md) | a Rust change has tests: do they run, in which configuration |
| core | [rust/silent-failure-hunter.md](rust/silent-failure-hunter.md) | Rust handles `Result`/`Option`, spawns work, or cleans up in `Drop` |
| review | [general/review/comment-analyzer.md](general/review/comment-analyzer.md) | comments or documentation comments were written or changed |
| review | [general/review/pr-review.md](general/review/pr-review.md) | a pull request, branch or whole diff needs an end-to-end review |
| design | [general/design/code-architect.md](general/design/code-architect.md) | a change needs a design that fits the existing code |
| design | [general/design/type-design-analyzer.md](general/design/type-design-analyzer.md) | a type is introduced or reshaped |
| design | [rust/design/type-design-analyzer.md](rust/design/type-design-analyzer.md) | a Rust type is introduced or reshaped |
| exploration | [general/exploration/code-explorer.md](general/exploration/code-explorer.md) | you need to know how something works before touching it |
| debugging | [general/debugging/root-cause-debugger.md](general/debugging/root-cause-debugger.md) | something is wrong and the cause is unknown |
| debugging | [rust/debugging/root-cause-debugger.md](rust/debugging/root-cause-debugger.md) | a Rust panic, crash, hang, flake or release-only failure has unknown cause |
| workflow | [general/workflow/branch-cleanup.md](general/workflow/branch-cleanup.md) | local branches whose remote is gone, and their worktrees, should be removed |
| workflow | [general/workflow/commit-and-pr.md](general/workflow/commit-and-pr.md) | asked to commit work, push it, or open a pull request |
| workflow | [general/workflow/feature-workflow.md](general/workflow/feature-workflow.md) | building a feature where building the wrong thing is the main risk |
| meta | [general/meta/rule-file-improver.md](general/meta/rule-file-improver.md) | `AGENTS.md` / `CLAUDE.md` should be checked, or a session's lessons recorded |
| docs | [general/docs/documentation-hygiene.md](general/docs/documentation-hygiene.md) | a decision, module, fixed crash, landed phase or agreed plan changes what the documents say |
| setup | [general/setup/agents-md-writer.md](general/setup/agents-md-writer.md) | a repository's `AGENTS.md` is written, or generated sections are merged into it |
| setup | [general/setup/formatter-linter-setup.md](general/setup/formatter-linter-setup.md) | a repository's formatter, linter and format-on-edit hook are set up or repaired |
| setup | [general/setup/repo-setup.md](general/setup/repo-setup.md) | a new or existing repository is to be made effective for agents |
| setup | [rust/setup/formatter-linter-setup.md](rust/setup/formatter-linter-setup.md) | a Rust repository's rustfmt, clippy, toolchain pin, build caches and target checks are set up |
| testing | [general/testing/characterization-tests.md](general/testing/characterization-tests.md) | behaviour must be pinned before a rewrite, refactor, port or upgrade |
| testing | [rust/testing/characterization-tests.md](rust/testing/characterization-tests.md) | Rust behaviour must be pinned before a rewrite, refactor or upgrade |
| concurrency | [general/concurrency/shared-state-reviewer.md](general/concurrency/shared-state-reviewer.md) | state is shared between threads, tasks or processes |
| concurrency | [rust/concurrency/lock-free-reviewer.md](rust/concurrency/lock-free-reviewer.md) | state is shared through atomics or hand-written synchronisation instead of a lock |
| performance | [general/performance/benchmark-designer.md](general/performance/benchmark-designer.md) | a performance question needs a believable number |
| performance | [general/performance/hot-path-reviewer.md](general/performance/hot-path-reviewer.md) | code runs per request, per connection or per item at volume |
| performance | [rust/performance/benchmark-designer.md](rust/performance/benchmark-designer.md) | a Rust performance number must hold up |
| performance | [rust/performance/build-profile-reviewer.md](rust/performance/build-profile-reviewer.md) | Cargo profiles, compiler flags, linker or build wrappers change, or a claim depends on them |
| performance | [rust/performance/hot-path-reviewer.md](rust/performance/hot-path-reviewer.md) | Rust runs per request, connection or poll and cost matters |
| performance | [rust/performance/memory-layout-reviewer.md](rust/performance/memory-layout-reviewer.md) | a type's size, alignment or placement matters: bulk, hot, shared, or FFI |
| performance | [rust/performance/zero-copy-reviewer.md](rust/performance/zero-copy-reviewer.md) | bytes move between IO, parsers and APIs on a path that runs often |
| platform | [general/platform/portability-reviewer.md](general/platform/portability-reviewer.md) | code must build or behave correctly in more than one environment |
| platform | [rust/platform/portability-reviewer.md](rust/platform/portability-reviewer.md) | `cfg`, cargo features, manifests, build scripts or platform APIs change |
| api | [general/api/public-api-reviewer.md](general/api/public-api-reviewer.md) | a surface other people's code depends on changes, or a release is prepared |
| api | [rust/api/public-api-reviewer.md](rust/api/public-api-reviewer.md) | a Rust library's public surface changes, or a release is prepared |
| security | [general/security/finding-verifier.md](general/security/finding-verifier.md) | a security finding must be confirmed or refuted before anyone acts |
| security | [general/security/secure-coding-patterns.md](general/security/secure-coding-patterns.md) | writing or reviewing code and dangerous constructs should be caught early |
| security | [general/security/security-auditor.md](general/security/security-auditor.md) | a trust boundary is added or code needs an adversarial read |
| security | [general/security/threat-model.md](general/security/threat-model.md) | security assumptions need writing down |
| upgrade | [general/upgrade/uplift-migrator.md](general/upgrade/uplift-migrator.md) | carrying out a version bump whose deltas are already known |
| upgrade | [general/upgrade/version-delta-analyst.md](general/upgrade/version-delta-analyst.md) | before bumping a language, runtime, framework, library or pinned fork |
| upgrade | [rust/upgrade/uplift-migrator.md](rust/upgrade/uplift-migrator.md) | carrying out such a bump with cargo |
| upgrade | [rust/upgrade/version-delta-analyst.md](rust/upgrade/version-delta-analyst.md) | before bumping a toolchain, edition, crate, fork or lockfile |
| unsafe | [rust/unsafe/unsafe-auditor.md](rust/unsafe/unsafe-auditor.md) | code contains `unsafe`, FFI, `transmute`, raw pointers, or a safe API over them |
