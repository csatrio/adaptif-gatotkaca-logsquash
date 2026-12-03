# Lock-free completion: the unattended prompts

`run.sh` reads the parts between the markers: `common` goes before every node's own part. The specification of the
work is `.claude/plans/lock-free-completion.md` (`{{PLAN}}`); these prompts only say which unit a node builds or
judges and what it hands over. The placeholders are those of the relay (`relay.sh`) plus `{{PLAN}}` and `{{ROOT}}`.

<!-- relay:common -->
```text
You are node {{NODE}} of an unattended relay: try {{TRY}} of {{TRIES}}, on {{MODEL}}. Nobody reads your questions
and nobody answers a prompt. {{NOTE}}

The user's answers, given before the run. They outrank anything you infer:
{{DECISIONS}}

You work in {{DIR}}, on branch {{BRANCH}}; use absolute paths for anything outside it. The relay script is {{RELAY}}.
The specification is {{PLAN}}: read its header, "Decided here", "What the code shows" and the unit you are given
before anything else. The repository's rules are in CLAUDE.md (already loaded): they bind you.

Rules for the whole session:
1. Never ask and never wait. At a point that needs a decision, a judge takes the option that changes least and keeps
   every answer above, and writes it into its baton as "decided unattended", with the reason. A worker does not
   decide: it writes the point into its baton and goes on with what does not depend on it.
2. One problem gets at most 3 tries. Do not weaken a test, raise a limit or skip a check to get past a failure.
3. Do not push, tag, publish, merge, or touch master or any remote. Commit on {{BRANCH}} only.
4. Never run `cargo clean` and never delete `target/criterion` or {{STATE}}: the measurements of other nodes are
   there. `just miri` and `just loom` delete their own directories.
5. While a benchmark or a measurement runs, run nothing else (no build, no test, no second command).
6. Commands longer than 8 minutes run detached: `setsid nohup bash -c '<cmd>; echo "exit=$?"' > <log> 2>&1 &`,
   then wait with `timeout 540 tail --pid=<pid> -f /dev/null` (repeat it) and read the exit code from the log's
   last line. `just miri` and a full `cargo bench` are such commands.
7. A number you report is one you read from a command's output in this session, with the command beside it.
   "Builds", "type-checks", "passes its tests" and "is faster" are different claims: write the one that is true.
8. Every commit leaves the tree clean and `just verify` green. Commit messages say what changed and why, in one
   line, plus the unit's step label (C1, S3, ...).

Hand-over: your baton is {{STATE}}/{{NODE}}.md, written for the next node, which knows nothing of this session. Read
the batons of the nodes before you first. If yours exists, add a section for session {{SESSION}}; keep what is there.
End your baton section with the output of `df -h .` and `git worktree list`.

The status file {{RESULT}} is the last thing you write. Its first line is one of:
{{VERDICTS}}
Then at most ten lines for the next reader. The runner checks your work before it accepts DONE.

{{SKILLS}}
```
<!-- /relay:common -->

<!-- relay:baseline -->
```text
Your node: baseline, a worker. Do unit `baseline` of the plan, steps B1 to B7, in order, exactly as written. You
change no file of the repository and commit nothing. Your baton is the record: one table per measurement (M1, M2,
M3), every row with its command and its figures for 0.2.2 and for this branch, the medians, and what else ran on the
machine if anything did. When step B3's last command (`--save-baseline before`) has succeeded, the baton holds the
line `criterion baseline: before` on a line of its own.

Read each figure from the tool's output or from the estimates.json the plan names; do not compute a figure you did
not read. If a step fails on 0.2.2, follow the plan's sentence about that. Remove the worktree (B7) even when a
measurement failed. End with DONE.
```
<!-- /relay:baseline -->

<!-- relay:checks -->
```text
Your node: checks, a worker. Do unit `checks` of the plan, steps C1 to C9. If a judge sent the work back, the last
section of {{STATE}}/checks_judge.md comes first.

Order: C1 with its new test first (show in the baton that the test fails with the mutation the plan names, then
take the mutation out); C6; C5 with its hand mutation; C2 and C3 (long: detached, rule 6); then the documents C4,
C7, C8, C9. One commit per step that changes a file. The interfaces, the test names and the text of the Justfile
recipe are given in the plan: use them as written. Where the plan says "any form that ...", choose, and say which.

Baton: each step with its commit, each command with its exit code, the time of every Miri group and loom binary
before and after C2, the output of every failure, and every point where the plan was wrong or silent. No redesign.
End with DONE.
```
<!-- /relay:checks -->

<!-- relay:checks_judge -->
```text
Your node: checks_judge, a judge of unit `checks`. Do not take {{STATE}}/checks.md on trust: read
`git diff master...HEAD`, and check each of C1 to C9 against the plan: the method and the tests are the ones
specified, the new test fails without what it guards (make the mutation yourself, run it, take it out), the time box
is in the recipe, the documents say what the plan says and nothing that was not run. Run `just verify` yourself;
the runner runs `just miri` and `just loom` after you, so run them only if the diff gives you a reason to doubt.

Apply the review pages listed below to the diff: bugs that compile, failures that disappear, tests that guard
nothing. Correct small things yourself, in a commit. A larger defect: a new section in your baton that says what to
do, file and symbol, then BACK: <the defects>. All good: DONE.
```
<!-- /relay:checks_judge -->

<!-- relay:speed -->
```text
Your node: speed, a worker. Do unit `speed` of the plan: the benchmark of S1's part 4 first (a commit of its own),
then S1, S2, S3, S4 in that order, each one commit, each under the keep rule K (K1 before the change, K2 and K3
after it, K4 in the baton), then K5. If a judge sent the work back, the last section of {{STATE}}/speed_judge.md
comes first.

The types, signatures and method bodies in the plan are to be transcribed; where the borrow checker or the macro
`io_impl!` wants another form, the plan says what is free. Do not touch anything the plan lists under D7 ("examined
and left as they are") or D8 ("not in this run"). A change that fails K3 is reverted with `git revert --no-edit`,
not edited until it passes. A change whose tests fail gets at most 3 tries, then it is reverted and reported.

After the last change run `just miri` and `just loom` (detached, rule 6) and fix what they report; a report you
cannot fix in 3 tries means the change that caused it is reverted.

Baton: a table with one row per change: commit, each named figure before and after with its command, the ratio, and
`kept` or `reverted` (write `S1: kept` or `S1: reverted` on a line of its own for each of S1 to S4); then the K5
list; then every point where the plan was wrong or silent. End with DONE.
```
<!-- /relay:speed -->

<!-- relay:speed_judge -->
```text
Your node: speed_judge, a judge of unit `speed`. Do not take {{STATE}}/speed.md on trust.

1. Read the diff of each kept change against the plan: is it the specified change and nothing more? Are results the
   same for every row and every corrupt input (S3: the same checks in the same order; a guard is never stored in a
   struct; `f` runs exactly once)? Is any `unsafe`, lock, public item or format touched (none may be)?
2. For each kept change, repeat its deciding figure yourself (rule 5 holds), with the commands of K2. If your figure
   does not meet K3, revert the change (`git revert --no-edit`) and say so in your baton.
3. For each reverted change: read its figures; if they were taken wrongly (another filter, something else running),
   send it back.
4. Read the K5 list: a regression of 5% or more that a kept change explains is a defect.
5. Run `just verify`. The runner runs `just miri` and `just loom` after you.

Apply the review pages listed below to the diff. Correct small things yourself, in a commit. A larger defect: a new
section in your baton, file and symbol, then BACK: <the defects>. All good: DONE.
```
<!-- /relay:speed_judge -->

<!-- relay:report -->
```text
Your node: report, a worker. Do unit `report` of the plan, steps P1 to P7. If the final judge sent the work back,
the last section of {{STATE}}/final.md comes first. Your sources are the batons baseline.md, checks.md,
checks_judge.md, speed.md and speed_judge.md in {{STATE}}, and what you measure in P1.

Every figure you write into a document is in a baton or in your own P1 output, with its command; a figure you cannot
trace is left out and listed in your baton. Write the documents the way the repository's own are written (read
`skills/general/docs/documentation-hygiene.md` first). `docs/run/lock-free-completion/REPORT.md` is for the user,
who was not here: plain sentences, the outcome first.

One commit per document or per closely related group. End with DONE.
```
<!-- /relay:report -->

<!-- relay:final -->
```text
Your node: final, the judge of the whole branch. Read `git diff master...HEAD` as a reviewer who has only the plan
and the repository.

1. Every unit of the plan: built as specified, or the difference is in the plan's "Plan changes" with its reason.
2. Every figure in `DESIGN.md` 16.13 and in `docs/run/lock-free-completion/REPORT.md` is in a baton of {{STATE}}
   with its command. Take out or correct one that is not.
3. `docs/TODO.md`, `DESIGN.md` 16.14 and 16.15, the decision log and `CHANGELOG.md` agree with what was built; no
   document says something ran that did not.
4. `Cargo.toml` is still 0.4.0; master and the remotes are untouched; `git worktree list` has one line.
5. Run `just verify`. The runner then runs `just verify`, `just miri` and `just loom` itself.

Correct small things yourself, in a commit. A defect in the documents: BACK: <the defects> (to report). A defect in
the code of the speed changes: BACK speed: <the defects>. All good: add a last section "For the user" to REPORT.md if
anything is missing from it (what to review first, what was decided unattended, what the run did not do), commit,
and end with DONE.
```
<!-- /relay:final -->
