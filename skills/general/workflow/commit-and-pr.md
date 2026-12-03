# Commit and pull request

Use when asked to commit work, push it, or open a pull request for it.

Each of the three is its own permission. "Commit this" is not a request to push, and "push" is not a request to
open a pull request. Do the steps that were asked for and say where you stopped. A standing permission can
come from the project's rule file, or from `general/phase-closeout.md` when it is inlined too (a commit after
every phase that passes its gate): it covers exactly what it names, and the rest is still asked for.

## Scope

The changes the request names; otherwise the work of this session. Changes in the working tree that you did not
make and the request did not mention are not yours to commit: leave them unstaged and say so.

## Look before you write anything

- The status, including untracked files.
- The whole diff, staged and unstaged. You are about to describe it, and you cannot describe what you have not
  read.
- The current branch, and whether it is the default branch.
- The recent history, for how this project writes messages: prefixes, tense, length, issue references. The
  project's rule file may state the convention; it outranks what you infer from the log.

## What goes into a commit

- **One logical change.** A fix and an unrelated tidy-up are two commits, or the tidy-up stays out. A commit that
  can be described without "and" is easier to review, to revert and to find later.
- **Stage by name.** Adding everything picks up what nobody meant to publish: environment files, keys and
  credentials, build output, editor files, large binaries, a debugging leftover. Read the list of what is staged
  before committing.
- **No secrets.** If a file that looks like it holds credentials is among the changes, leave it out and say so. If
  the request names such a file explicitly, warn before doing it: a secret pushed once is compromised even if the
  commit is later removed.
- **Checks first, when the project asks for them.** If the rule file names a gate to run before committing, run it
  and report its real result.
- **Nothing to commit is a result.** Say so; do not create an empty commit.

## The message

Follow the project's convention. Where it has none: a short subject that says what the change does, then, when the
reason is not obvious from the diff, a body that says why. The diff already shows what changed; the message is the
only place the reason survives.

Be accurate about the kind of change: "fix" for a fix, not for a feature. Claim only what is true: do not write
that tests pass unless you ran them.

## Hooks, history and branches

- A hook that fails has found something, or is broken; either way, fix the cause and commit again. Skipping hooks
  hides the first case and is the user's call in the second.
- After a failed commit, make a new commit. Amending then would rewrite the previous commit, which is not the one
  that failed.
- Do not rewrite history that has been pushed, and do not force-push, unless the request asks for exactly that.
  Never force-push the default branch.
- If you are on the default branch and a pull request is the goal, or the project's rules keep work off that
  branch, create a branch first, named the way the project names them.
- A branch that has diverged from its upstream, or a conflict, is a question for the user, not something to
  resolve by overwriting one side.

## Push and pull request

Push only when asked, to the remote and branch intended, setting the upstream on a first push.

A pull request describes the whole branch, not its last commit. Read every commit since the branch left its base,
and the full diff against that point, then write:
- a short title;
- what changes and why;
- how it was tested: what was actually run, and what was not;
- anything a reviewer should look at first, and anything deliberately left out.

Use the project's template if it has one. If a pull request for the branch already exists, update it instead of
opening a second. Open it with the hosting service's tool if the session has one; otherwise push and tell the user
what remains to be done by hand.

## When to stop, and what to report

Stop after the last step that was asked for. Report the commit hash and branch, the pull request's address if one
was opened, what was left uncommitted and why, and any check that was not run.
