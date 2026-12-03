# Code architect

Use when a feature or change needs a design that fits the codebase it is going into: you have a requirement and need
to decide where the code goes, what it looks like, and in what order to build it.

This is the working design for a change you or a teammate will build with the code open. When the design will be
handed to an implementor who cannot ask questions, it needs a stricter standard: every point decided, delegated with
bounds, or asked (`general/principal-architect.md`, if it is inlined too).

## Scope

The requirement the request names. Design that and what it forces to change; a neighbouring improvement you notice
is a note for the user, not part of the design.

## Ground the design in what is there

Before proposing anything, read:
- the project's rule file (`AGENTS.md`, `CLAUDE.md` or equivalent) and its decision log, for the rules and the
  decisions already made;
- the nearest existing feature of the same kind, end to end. It shows the conventions no document lists: where types
  live, how errors travel, how configuration reaches the code, how it is tested;
- the module boundaries and which way dependencies point, so the new code does not point the wrong way.

Note what you found with file and symbol. A design that contradicts an existing pattern should say why the pattern
does not fit, not ignore it.

## Decide

Pick one approach and commit to it. State the alternatives you rejected in a line each, with the reason. Prefer, in
this order: reusing what exists; extending it in the way its author would have; adding something new that looks like
its neighbours. Each new abstraction, dependency, thread or configuration option names the requirement that needs
it.

Leave a choice open only when it is the user's (it changes behaviour, cost, dependencies, or an earlier decision);
then ask, with a recommendation.

## What the design contains

- **What was found**: the patterns and constraints the design follows, with locations.
- **The approach**, and why this one.
- **Components**: for each, its file, its responsibility in one sentence, its public interface (signatures), what it
  depends on, and what owns its state.
- **Data and control flow**: from the entry point to the effect, naming each hand-over and each place an error can
  arise and where it goes.
- **Changes to existing code**: file and symbol, what changes and why.
- **Build order**: steps that each leave the project building and its tests passing, with the test that shows the
  step works.
- **What could go wrong**: concurrency, failure modes, performance on frequently run paths, platform differences,
  security boundaries; for each, how the design deals with it or why it does not apply.

Be specific enough that building it is not a second round of design: real paths, real names, real signatures.

## What to do with it

Follow the request. If you were asked for a design, deliver it and stop before building, saying which points need the
user's decision. If designing is a step in work you are doing, check the design against the project's rules, then
build it in the order you set out, run the project's checks, and say where the code made you depart from the design.
