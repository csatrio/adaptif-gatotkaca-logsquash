# Test design

Use when you are writing, splitting or running tests: many small ones that together cover broad scenarios, and big
or integration ones that are watched while they run, so a hang is caught in minutes.

A test run answers two questions: what is broken, and is it still moving. Small tests answer the first by name.
A big test cannot be made small, so it has to answer the second while it runs. A run that prints nothing answers
neither: a hang and slow work look the same.

## Scope

The tests the request names; otherwise the tests for the work at hand in this session. The project's rule file
outranks the numbers and the marker text below.

## Many small tests, broad scenarios

- **One scenario per test, named for it**, with one reason to fail. A test that tours several scenarios stops at
  its first failure and hides the rest.
- **Breadth comes from the number of tests, not their size.** List the scenarios before writing: each branch and
  early return; empty, one, the limit and one past it; malformed input; each error; a retry, a repeat, an
  interruption. A table of cases is fine when every case runs and reports under its own name.
- **Small means it finishes in under 60 seconds**; 59 seconds still counts. This is a ceiling, not a target. At 60
  seconds or more, split it, or treat it as big. A narrower budget that another rule sets for a special run still
  applies to that run.

## Every test speaks

No test is silent, passing or not:
- when it passes it prints `--OK-- <test name>`;
- when it fails it prints `--KO-- <test name>`, beside the usual failure report: the scenario, the input, what was
  expected, what happened, and the seed of anything random.

One whole line each, the same two markers everywhere: they are made to be found by a plain search, and the name
keeps them readable when tests run in parallel. Make it a shared helper that prints `--KO--` unless the test
reached its end and said so. A helper that prints `--OK--` unless something was thrown reports a failure that was
returned as a pass.

Then confirm the lines arrive while the run is going. Many test runners hold a test's output until it ends. See one
`--OK--` and one `--KO--`, made by breaking a test on purpose, in the output of the command the project uses. A test
that prints neither did not finish, or does not use the helper.

A long run need not put every line on the screen: keep all of them in a log, and show the failures, the progress
and the counts.

## Big and integration tests

Their cost cannot be avoided, so they are made observable:
- **A progress line every 15 to 20 seconds**, saying where the test is and what has advanced:
  `--PROGRESS-- <test name> phase=replay done=4200/10000`.
- **Printed by the work itself, from values the work moves**: items done, bytes read, the step reached. A timer
  thread that prints "still running" keeps printing while the test is deadlocked, and so does a retry loop that
  prints its unchanged state. No clock reading or tick number in the line: it makes every line look new.
- **A long single step** (a download, a container start, a migration) gets its progress from what it can show:
  bytes received, a log line of the service, rows copied. If it can show nothing, state in a comment on the test
  how long it is quiet and why, and allow that test that many more checks.
- **A total time limit** as well, stated for the test or its tier. A livelock whose counters rise looks like
  progress to every other check.

## The nag

Run a big test in the background, with a check once a minute that cannot be forgotten: a watcher script that prints
a line at each check, or your session's own timer. At each check, compare the output with the last check.

- **New progress** is a line not seen before: a `--OK--`, a `--KO--`, a progress line whose state changed. New
  bytes alone are not progress.
- **Three checks in a row with no new progress: kill it**, the whole process tree, and confirm nothing it started
  is still running (servers, containers, child processes keep ports and files). A declared quiet step raises the
  number for that test only.
- **At the total limit, kill it**, progress or not.
- **Read the output at each check**, not only the verdict. The same error repeating under a rising counter is
  reason to stop early.

A watcher that never fired is not known to work: run it once against something that hangs.

## After a kill

Do not run it again unchanged, and do not raise a limit, before the cause is named.

1. Take the last progress line of each unfinished test, the tests that printed no marker, and the processes and
   their stacks if they were still readable.
2. If the output cannot say where it stopped, improve the progress lines first.
3. Narrow it to a small test that reproduces the fault (`general/debugging/root-cause-debugger.md`, if it is
   inlined too).
4. **Confident of the cause: fix it at once.** Apply the skills that fit the fix, for example
   `general/silent-failure-hunter.md` when a swallowed error, retry or fallback let it hang. Keep the small test,
   and run the big one again.
5. **Not confident: gather more.** Add logging, narrow further, diagnose again. Still unsure after two such rounds,
   ask the user, with the evidence and the likely causes. Do not commit a guessed fix.

## What to deliver

Follow the request. Asked only which tests are needed or why a run stalled, give that and stop. Otherwise write the
tests where the project keeps them, run them watched, and report: the scenarios covered and those left out; how you
saw both markers arrive; each big test's progress lines and limits; the `--OK--` and `--KO--` counts; every kill,
with its cause or what is still unknown; and what was not run.
