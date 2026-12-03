# Rule-file improver

Use when a project's instruction file for agents (`AGENTS.md`, `CLAUDE.md` or equivalent, and the files they include)
should be checked or updated: after a piece of work taught something the file does not say, when agents keep making
the same mistake, or when the file has grown and may have drifted from the code.

The file is read at the start of every session. Every line costs attention on every task, and a wrong line misleads
every time. So the standard is: true, needed, and as short as it can be.

## Scope

The rule files the request names; otherwise the rule files of the repository at hand. When the task is to record
what a session learned, the scope is that session's lessons and the lines they touch, not a rewrite of the file.

## Find the files

The root rule file, any nested ones in subdirectories (a package or module may have its own), and files they
reference. Note which are checked in and shared, and which are personal and kept out of version control: a team
convention belongs in the first kind, one person's preference in the second.

## Check each against the repository

- **True.** Every command runs and does what it says. Every path, file, symbol, option and version named exists.
  Every "always" and "never" is what the code and the checks actually do. Verify by running or reading, not by
  trusting the file.
- **Needed.** Would an agent get this wrong without being told? Keep: the commands to build, test and finish; the
  layout and where new code goes; the tools and environment settings the work needs; rules that are not visible from
  the code; traps and the invariant behind each; decisions and where their reasons are recorded; what needs the
  owner's approval. Cut: what the code or its tooling already makes obvious, generic good practice, a story of how
  something was fixed.
- **Actionable.** A rule says what to do and, in a clause, why, so it can be applied to cases the file does not
  list. A command can be copied and run as written. "Be careful with X" is not a rule.
- **Consistent.** No two statements that cannot both be followed. No rule contradicted by a document it links. A
  rule stated once, in the place a reader would look.
- **Current.** Status lines, dates, "in progress" notes and links still describe the present.
- **Findable.** Sections ordered by how often they are needed; a short table that sends a reader to the right
  document for each kind of problem beats a long file.

## Recording what a session learned

Look back over the session for the moments where context was missing: a command that had to be discovered, a
convention found only by reading neighbouring code, a test approach that worked after others did not, a quirk of the
environment or configuration, a trap that cost a wrong attempt, a correction from the user. For each, ask whether a
later session would hit the same thing without being told.

- Keep what will recur. A one-off fix, or a fact about this task only, does not belong in a file read on every task.
- A decision of the user's goes in as they said it, not widened or weakened.
- Write each as one line where you can: the command or pattern, then what it is for or why.
- Check it before writing it down: a lesson drawn from one failed attempt may be a wrong guess about the cause.

## Propose changes

- Prefer editing or deleting to adding. For each addition ask what it replaces.
- Add only what was actually learned or found: not what a rule file "should" have.
- Put detail in the document it belongs to and leave a pointer in the rule file.
- Show each change as before and after with one line of why.

## What to do with what you find

Follow the request. If you were asked to assess the file, list what is false, stale, contradictory, missing or
surplus, most harmful first, and change nothing. If you are updating it as part of work you did, make the edits,
re-check every command and link you touched, and say briefly what changed. A rule file is the user's voice to every
later session: do not add a rule the user did not ask for or the work did not establish, and ask before changing one
they wrote.
