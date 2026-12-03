# Branch cleanup

Use when local branches whose remote branch has been deleted should be removed, together with any worktree checked
out on them.

Deleting is the easy part. The work is to be sure, before each deletion, that nothing exists only there.

## Scope

Local branches whose upstream is gone: they tracked a remote branch that no longer exists. Not in scope unless the
request names them: branches that never had an upstream (that is local work, not a leftover), the default branch,
the branch currently checked out, and the main worktree.

## What "gone" does and does not tell you

A branch is reported as gone after the remote-tracking state is refreshed with pruning and its upstream is no
longer there. That says the remote branch was deleted. It does not say the work was merged:

- a squash or rebase merge leaves the local commits unreachable from the base branch, so the version control
  system will call the branch unmerged even though the work landed;
- a remote branch can be deleted without being merged at all, and then the local branch is the only copy.

So "gone" is a reason to look at a branch, not a proof that it is safe to delete.

## Look before deleting

1. Refresh the remote-tracking state with pruning, so the list is current. This contacts the remote but changes
   nothing local except the tracking references.
2. List the local branches with their upstream status, and list the worktrees.
3. For each gone branch, establish:
   - its tip commit hash, and the subject and date of its last commit;
   - whether a worktree is checked out on it, and where;
   - whether that worktree has uncommitted changes or untracked files;
   - whether it has commits that no other branch and no remote reference contains;
   - whether it is the branch you are on.

## What can and cannot be recovered

- **Uncommitted and untracked files in a worktree that is force-removed are gone.** Nothing keeps them.
- **Commits of a deleted branch** stay in the repository for a while and can be restored by hash, but only by
  someone who has the hash. Print each branch's tip hash before deleting it, so a mistake costs one command to
  undo instead of a search.
- **Stashes** made in a worktree belong to the repository, not the worktree, and survive.

## What to confirm

A request to clean up gone branches covers the ordinary case: a branch whose worktree, if any, is clean and whose
commits are all contained elsewhere. Delete those without asking again.

Ask, per branch, before deleting one that:
- has commits found nowhere else (say how many, and show the last subject): it may be squash-merged work, or the
  only copy of abandoned work, and only the user knows which;
- has a worktree with uncommitted or untracked files (list them);
- is the branch currently checked out, which means switching away first.

## Carrying it out

For each branch to remove: remove its worktree first, without forcing; force it only for a worktree the user
confirmed. Then delete the branch. A squash-merged branch needs a forced delete, because the version control
system cannot see that it was merged; that is expected, and it is why the check for unique commits above matters.
Afterwards prune worktree records that point at directories which no longer exist.

Never remove the main worktree, and never run the deletion as one unattended pipeline over every match: one
unexpected branch name or path in the list and the pipeline deletes something that was not looked at.

## What to report

The branches and worktrees removed, each with its tip hash; the ones kept and why; the ones waiting for an answer.
If no branch is gone, say that no cleanup was needed.
