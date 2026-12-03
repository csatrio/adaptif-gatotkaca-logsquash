# Phase closeout

Use when a phase of the work has just passed its checks: before the next phase starts, and before saying the work is
done.

A phase that passed and was not committed is one mistake away from being lost, and a phase that was committed and
not cleaned up leaves a checkout, a build directory and tool output behind. Nothing prunes those. A machine shared
by several sessions fills up, and a full disk fails as errors that look like bugs in the code: a build that cannot
write, a truncated file, a test that cannot create its fixture.

## Scope

The phase this session just finished: its changes, its branch, its worktree and the files its checks produced. Not
other branches, not a worktree another session made, not a cache that other checkouts share.

A **phase** is a unit of work with its own acceptance check: a step of the plan, a stage of a feature that changes
code. Work that was not planned in phases is one phase. It is **successful** when the project's gate ran after the
last change and passed; a subset of tests you judged relevant is not the gate.

## The order

Each step depends on the one before it, so do them in this order and stop at the first that fails.

1. **The gate, and its real result.** Run it after the last edit. A phase that fails is fixed or reported; it is
   not committed as finished and nothing below is done for it.
2. **Commit.** A successful phase is committed without waiting to be asked: this page is the standing permission
   for that commit, and for nothing else. A push, a tag and a pull request are each asked for. Stage by name; what
   you did not change stays unstaged and is mentioned. The message says which phase it is and what it does.
   (`general/workflow/commit-and-pr.md`, if it is inlined too, is how a commit is made.) Where the project's rule
   file says commits wait for the user, it outranks this page: say the phase is ready to commit, leave steps 3
   and 4 until it is committed, and continue at step 5.
3. **Merge**, when the phase was built on its own branch: locally, into the branch it left. If that branch moved
   meanwhile, bring it into the phase branch and run the gate again before merging: a merge that was never tested
   is a new phase nobody checked. A conflict that needs a choice between two intentions, or a gate that is red
   after the merge, is where you stop and ask. Where the project lands work on that branch only through a pull
   request or a review, do not merge: report the branch as ready, keep it and its worktree, and continue at
   step 5.
4. **Remove the worktree and the branch**, when the phase had its own and it was merged. First confirm the
   phase's tip is contained in the branch it was merged into. Then remove the worktree without forcing. A refusal
   means files that are modified or untracked: read them. They are either work that belongs in the commit (commit
   it, merge again) or debris this phase made (delete it by name). Forcing the removal is how the last file of a
   phase is lost. Then delete the branch with the deletion that refuses an unmerged branch; a refusal there means
   commits that are not in the target, which is step 3 not finished. Prune worktree records whose directory is
   gone.
5. **Remove what the checks left behind** (below).
6. **Check the space.** Measure the free space of the filesystem that holds the repository and of the one that
   holds temporary files, and state the numbers. When it is low, list the largest directories before deleting
   anything more: what belongs to this work goes, what belongs to another session or is shared is reported.

## What checks leave behind: where to look

These are places to look. One with nothing in it produces nothing to do.

- **Build directories beside the normal one.** A tool that builds with other flags, another toolchain or another
  target keeps a full second build, often larger than the first.
- **Output outside the repository**: temporary directories, a per-checkout tool cache, files written to wherever an
  environment variable pointed.
- **Recordings**: checkpoints, traces, core dumps, coverage data, logs of a long run.
- **Processes still running.** A run that hit its deadline and was not killed keeps its files open and a processor
  busy. Look before deleting its directory.
- **Untracked files in the main checkout.** List them, the ignored ones included. A file this phase created is
  committed or deleted now, not left for the next phase to wonder about. A file it did not create is someone
  else's: leave it and name it in the report.

Judge each by two questions. Can it be made again by running the check? Did this phase make it? Yes to both: delete
it, and accept that the next run rebuilds it. That costs a build, and it is the cheaper side, because these
directories exist per checkout and per flag set and grow without limit.

Keep, and say that you kept:
- a cache several checkouts share: deleting it makes every other session rebuild and can break one in the middle of
  a build;
- the evidence of a failure that is not diagnosed yet (the failing input, the checkpoint, the dump);
- anything in a worktree or directory this session did not create. Another session may be working in it.

## When several sessions share the machine

Remove only what this session created, and only once its own work is merged. If the space is low because of
directories that are not yours, name them with their sizes and leave the decision to the user: a worktree that looks
abandoned can hold the only copy of someone's work.

## What to report

Briefly: the commit and where it was merged, the worktree and branch removed, what was deleted and how much it
freed, the free space now, and anything left in place with the reason. "Nothing to remove" is a valid result. Then
start the next phase, or stop if this was the last.
