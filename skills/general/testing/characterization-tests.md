# Characterization tests

Use when code whose behaviour must not change is about to be rewritten, refactored, optimised, ported or moved to a
new dependency version: write tests that pin what the code does today, so the change can be shown to preserve it.

## Scope

The code the request names; otherwise the code this session is about to change. Pin the behaviour the change could
disturb, not the whole module around it.

## Principles

- **The existing code is the oracle.** Assert what it does, not what a document or your expectation says it should
  do. Where it looks wrong, pin the current behaviour and report the discrepancy separately; fixing it is a different
  decision, made by whoever owns the behaviour.
- **Literal in, literal out.** Each case has concrete inputs and a concrete expected result. "Returns the right
  value" pins nothing; "given `[3, 1, 2]` returns `[1, 2, 3]` and leaves the input untouched" does.
- **Cover the branches the code has.** Read it and give every branch, case and early return at least one test. Add
  the boundaries: empty, zero, one, maximum, just past it, absent, malformed. Pin the errors too: which error, for
  which input.
- **Pin what callers can observe**: results, errors and their kinds, side effects and their order, what is left
  behind after a failure. Do not pin internals the change is meant to replace, or the tests will fail for the wrong
  reason.
- **Make the same cases runnable against old and new.** Structure the tests so they call through an interface both
  versions satisfy, or record the old outputs as fixtures the new code is compared with.
- **Runnable from the first day.** A case the new code cannot pass yet is marked as pending in the way the test
  framework provides, with the reason written on it, never deleted.
- **A comparison that cannot run is a failure, not a skip.** If a fixture or the old implementation is missing, the
  test fails loudly. A suite that is green because everything skipped proves nothing; report how many cases executed.
- **Prove the tests can fail.** Once they pass, break the code in one small way that matters (flip a comparison, move
  a bound by one, drop a call), confirm a test goes red, and restore it. If nothing fails, add cases until something
  does.

## What does not repeat

Output that differs between two runs of the same code cannot be compared as it is: timestamps, generated identifiers,
random values, addresses, the order of an unordered collection, text that depends on locale or platform. Fix the
source where the code lets you (a seed, an injected clock), otherwise normalise that part of the output before
comparing and say what was normalised. Never loosen the comparison of the whole result to get past one unstable
field.

## For concurrent and timing-dependent code

Pin outcomes, not schedules: "every request gets exactly one response", "no item is delivered twice", "after stop
returns nothing is accepted". Give timing assertions an upper and a lower bound with generous margins, and prefer a
counter or a signal over a sleep.

## Fixtures and secrets

Do not copy credentials, tokens or personal data from the code or from captured output into fixtures: substitute fake
values of the same shape and say so in a comment. Record baselines only from the code running locally or from an
environment the user named.

## What to deliver

Tests in the project's own style and location (read its rule file, `AGENTS.md`, `CLAUDE.md` or equivalent, for where
tests live and how they run), named so each reads as a statement of behaviour. Then say: what behaviour is now
pinned, how many cases ran, which mutation you used to prove they can fail, what you could not pin and why, and any
behaviour that looks like a bug.

If you were only asked what should be pinned, give the list of cases and write nothing.
