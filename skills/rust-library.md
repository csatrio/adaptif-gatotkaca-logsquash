# Rust library

For a repository whose product is a Rust crate other code depends on: a runtime, an engine, a protocol
implementation, a utility crate. Its risks are soundness, a public surface that is hard to change, behaviour that
differs by target and feature set, and performance claims.

```skills
general/code-reviewer.md
general/silent-failure-hunter.md
general/pr-test-analyzer.md
general/code-simplifier.md
general/architecture-critic.md
general/principal-architect.md
general/phase-closeout.md
general/review/pr-review.md
general/review/comment-analyzer.md
general/design/code-architect.md
general/design/type-design-analyzer.md
general/exploration/code-explorer.md
general/testing/characterization-tests.md
general/testing/test-design.md
general/concurrency/async-reviewer.md
general/concurrency/shared-state-reviewer.md
general/performance/hot-path-reviewer.md
general/performance/benchmark-designer.md
general/platform/portability-reviewer.md
general/api/public-api-reviewer.md
general/security/security-auditor.md
general/security/secure-coding-patterns.md
general/security/finding-verifier.md
general/upgrade/version-delta-analyst.md
general/upgrade/uplift-migrator.md
general/debugging/root-cause-debugger.md
general/workflow/feature-workflow.md
general/workflow/commit-and-pr.md
general/workflow/branch-cleanup.md
general/meta/rule-file-improver.md
rust/code-reviewer.md
rust/silent-failure-hunter.md
rust/pr-test-analyzer.md
rust/code-simplifier.md
rust/phase-closeout.md
rust/unsafe/unsafe-auditor.md
rust/unsafe/miri-tests.md
rust/concurrency/lock-free-reviewer.md
rust/concurrency/loom-models.md
rust/concurrency/async-reviewer.md
rust/performance/hot-path-reviewer.md
rust/performance/zero-copy-reviewer.md
rust/performance/memory-layout-reviewer.md
rust/performance/build-profile-reviewer.md
rust/performance/benchmark-designer.md
rust/design/type-design-analyzer.md
rust/design/macro-reviewer.md
rust/api/public-api-reviewer.md
rust/platform/portability-reviewer.md
rust/testing/characterization-tests.md
rust/testing/test-design.md
rust/upgrade/version-delta-analyst.md
rust/upgrade/uplift-migrator.md
rust/debugging/root-cause-debugger.md
general/docs/documentation-hygiene.md
general/setup/repo-setup.md
general/setup/agents-md-writer.md
general/setup/formatter-linter-setup.md
rust/setup/formatter-linter-setup.md
```

A general page and the Rust page at the same path are one lens: inline both.

## Every piece of work
| Lens | Inline |
|---|---|
| Bugs and the project's rules | `skills/general/code-reviewer.md` + `skills/rust/code-reviewer.md` |
| Failures that disappear | `skills/general/silent-failure-hunter.md` + `skills/rust/silent-failure-hunter.md` |
| Tests that would catch a wrong change | `skills/general/pr-test-analyzer.md` + `skills/rust/pr-test-analyzer.md` |
| Clarity, same behaviour | `skills/general/code-simplifier.md` + `skills/rust/code-simplifier.md` |
| A design or plan, read skeptically | `skills/general/architecture-critic.md` |
| A design handed to an implementor | `skills/general/principal-architect.md` |
| A phase that passed its checks | `skills/general/phase-closeout.md` + `skills/rust/phase-closeout.md` |

## By what the change touches
| The change touches | Add |
|---|---|
| writing, splitting or running tests; a long test run to watch | `skills/general/testing/test-design.md` + `skills/rust/testing/test-design.md` |
| `unsafe`, FFI, `transmute`, raw pointers | `skills/rust/unsafe/unsafe-auditor.md` |
| tests for `unsafe` code; a miri run too slow to run on every change | `skills/rust/unsafe/miri-tests.md` |
| tests for atomics and hand-written synchronisation; a loom model that runs too long | `skills/rust/concurrency/loom-models.md` |
| atomics, hand-written synchronisation | `skills/general/concurrency/shared-state-reviewer.md` + `skills/rust/concurrency/lock-free-reviewer.md` |
| futures, `poll`, tasks, cancellation, shutdown | `skills/general/concurrency/async-reviewer.md` + `skills/rust/concurrency/async-reviewer.md` |
| code that runs per request, connection or poll | `skills/general/performance/hot-path-reviewer.md` + `skills/rust/performance/hot-path-reviewer.md` |
| buffers between IO, parsers and APIs | `skills/rust/performance/zero-copy-reviewer.md` |
| a type's size, alignment, field order, sharing between threads | `skills/rust/performance/memory-layout-reviewer.md` |
| Cargo profiles, compiler flags, linker, build wrappers | `skills/rust/performance/build-profile-reviewer.md` |
| a performance claim | `skills/general/performance/benchmark-designer.md` + `skills/rust/performance/benchmark-designer.md` |
| a new or reshaped type | `skills/general/design/type-design-analyzer.md` + `skills/rust/design/type-design-analyzer.md` |
| a macro, or a macro chosen over a generic or `dyn` | `skills/rust/design/macro-reviewer.md` |
| the public surface, or a release | `skills/general/api/public-api-reviewer.md` + `skills/rust/api/public-api-reviewer.md` |
| `cfg`, features, manifests, build scripts, targets | `skills/general/platform/portability-reviewer.md` + `skills/rust/platform/portability-reviewer.md` |
| input from outside the process, a trust boundary | `skills/general/security/security-auditor.md`, `skills/general/security/secure-coding-patterns.md` |
| a reported vulnerability | `skills/general/security/finding-verifier.md` |
| a toolchain, edition, crate or fork bump | `skills/general/upgrade/version-delta-analyst.md` + `skills/rust/upgrade/version-delta-analyst.md`, then both `uplift-migrator.md` pages |
| a rewrite or refactor of code whose behaviour must not move | `skills/general/testing/characterization-tests.md` + `skills/rust/testing/characterization-tests.md` |
| a crash, hang or flake | `skills/general/debugging/root-cause-debugger.md` + `skills/rust/debugging/root-cause-debugger.md` |
| code you do not know yet | `skills/general/exploration/code-explorer.md`, then `skills/general/design/code-architect.md` |
| comments and doc comments | `skills/general/review/comment-analyzer.md` |
| a feature from request to done | `skills/general/workflow/feature-workflow.md` |
| a whole branch before it is merged | `skills/general/review/pr-review.md` |
| a commit, a push, a pull request, stale branches | `skills/general/workflow/commit-and-pr.md`, `skills/general/workflow/branch-cleanup.md` |
| the rule file itself | `skills/general/meta/rule-file-improver.md` |
| documents, the decision log, plans, gotchas | `skills/general/docs/documentation-hygiene.md` |
| setting the repository up; the formatter, linter and format hook | `skills/general/setup/repo-setup.md`, `skills/general/setup/agents-md-writer.md`, `skills/general/setup/formatter-linter-setup.md` + `skills/rust/setup/formatter-linter-setup.md` |

## Paste into the repository's AGENTS.md
```markdown
## Skills (`skills/`): guidance inlined into a prompt
A skill is a page of guidance pasted into a prompt (`@skills/<path>.md`) and applied by the agent that reads it, in
the session it is already in. Nothing launches it. The pages are copies from the gatotkaca skills academy
(`skills/ACADEMY.md`): change them there and install again, not here. Which page for which change:
`skills/rust-library.md`.

- A page in `skills/general/` and the page at the same path in `skills/rust/` are one lens: inline both.
- **Every piece of work**: `code-reviewer`, `silent-failure-hunter`, `pr-test-analyzer`, `code-simplifier` (general
  and rust), and `skills/general/architecture-critic.md` for a design.
- **By what the change touches**: `skills/rust/unsafe/unsafe-auditor.md` for any `unsafe`, with
  `skills/rust/unsafe/miri-tests.md` for its tests; `skills/rust/concurrency/lock-free-reviewer.md` for atomics,
  with `skills/rust/concurrency/loom-models.md` for its models; `concurrency/async-reviewer` for futures and
  cancellation; `performance/hot-path-reviewer` and `skills/rust/performance/zero-copy-reviewer.md` for per-request
  code; `platform/portability-reviewer` for `cfg`, features and manifests; `api/public-api-reviewer` before a
  release; `upgrade/*` for a toolchain or crate bump; `debugging/root-cause-debugger` for a crash, hang or flake.
- **A design handed to someone else to implement** follows `skills/general/principal-architect.md`.
- **When a phase has passed its checks**: commit it, merge it locally, remove its worktree and what the checks
  left behind, as `skills/general/phase-closeout.md` and `skills/rust/phase-closeout.md` say.
- This file outranks every skill page. A skill says what to look for; the rules are here.
```

## Example prompt
```text
Review the uncommitted changes to the connection pool. Asked for a review: findings only, change nothing.

@skills/general/code-reviewer.md
@skills/rust/code-reviewer.md
@skills/general/concurrency/shared-state-reviewer.md
@skills/rust/concurrency/lock-free-reviewer.md
@skills/rust/unsafe/unsafe-auditor.md
```
