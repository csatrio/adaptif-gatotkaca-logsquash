# Code simplifier

Use when code works and should be made easier to read and maintain without changing what it does.

## The one constraint

Behaviour stays exactly the same: outputs, errors and their kinds, side effects and their order, performance
characteristics a caller could rely on, and the public interface. If a simplification would change any of these, it is
a different kind of change; leave it out and mention it.

## Scope

Simplify what the request names. If it names nothing, stay within the code written or changed in this session. Do not
tidy neighbouring code because you are passing through: an unrelated edit makes the real change harder to review.

## What makes code simpler

- **Less to hold in your head.** Flatten nesting with early returns; split a function that does two things; turn a
  long chain of conditions into a named value or one multi-way branch.
- **Less code that does nothing.** Remove an abstraction with one use, a wrapper that only forwards, a parameter that
  is always the same value, dead branches, a second copy of logic that already exists nearby.
- **Names that carry the meaning.** Rename what the reader has to work out. Keep names the project already uses for
  the same thing.
- **Comments that earn their place.** Remove one that repeats the code. Keep or add one that says why, or that warns
  about something the code cannot show.
- **The project's way.** Read its rule file (`AGENTS.md`, `CLAUDE.md` or equivalent) and the code around the change,
  and match them: structure, naming, error handling, formatting. Where the project has no rule, follow the surrounding
  code, not your own habits.

## Where to stop

Shorter is not the goal; clearer is. Leave the code alone, or go the other way, when a change would:
- pack several steps into one dense expression (nested conditional expressions, long chained calls);
- need the reader to know a trick;
- merge things that change for different reasons;
- remove a boundary that keeps the code organised or testable;
- make a failure harder to locate when debugging.

If the code is already clear, the right result is no change.

## What to do with what you find

Follow the request. If you were asked what could be simpler, list the changes with their location and the reason, and
edit nothing. If you are tidying your own work in progress, make the changes, run the project's checks to confirm
nothing moved, and say briefly what you changed; mention only changes a reader would want to know about. When several
lenses are applied together, give one merged account, not one report per lens.
