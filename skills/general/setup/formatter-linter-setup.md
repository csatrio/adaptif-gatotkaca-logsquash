# Formatter and linter setup

Use when a repository's formatter, linter and format-on-edit hook are being set up or repaired, so that what an agent
writes is already in the repository's format and the gate reports problems and nothing else.

An agent that lays code out by hand pays twice: it spends output on indentation and wrapping, and the result still
differs from the formatter's, so the next format run produces a diff that hides the real change. The cure is to take
layout away from the writer: one formatter per language, its configuration checked in, run on every file as it is
edited and run again by the gate. The values given here and in the language pages are our defaults for a new
repository; an existing repository's own configuration and rule file outrank them.

## Scope

The formatter, linter, hook, recipes and ignore lists of the repository the request names; otherwise the one at hand.
The code itself is out of scope: reformatting what already exists is a separate decision (see "An existing
repository"). Where a setup script and templates are at hand, let them write the files and use this page to tailor
and check the result; without them, write the files from this page and the language page.

## One formatter and one configuration, in four places

- **The on-edit hook** formats the file that was just edited.
- **`just fmt`** formats the tree: the path for edits made through the shell, by another tool, or in a harness with
  no hook.
- **`just check`** runs the same formatter in check mode (no writes) and the linter; `just verify`, the done gate,
  includes it.
- **The editor** follows `.editorconfig` for what the formatter does not own: charset, line endings, the final
  newline, indentation of files no formatter covers.

All four must resolve to the same binary, the same version and the same configuration file. When two disagree (a
hook calling a global tool while the gate calls the project's, a recipe passing a flag the hook does not), every
edit flaps between two layouts and the check fails on code nobody touched. So configuration lives in a file in the
repository, not in flags repeated at call sites, and tools are run through recipes so their flags are the gate's.

## The on-edit hook

The hook is what makes formatting cost nothing. It must:
- read the edited file's path from the hook's input and format only that file, not the tree;
- choose the formatter by file type and use the repository's configuration;
- never fail the edit: a file the formatter rejects (a syntax error in the middle of a change) is left as written,
  and the check reports it later;
- skip vendored and generated files;
- print nothing.

A hook belongs to one harness. As an example, for Claude Code it is a `PostToolUse` entry in `.claude/settings.json`
that matches the edit tools and runs a script kept in the repository. Say in the rule file that the hook exists and
what follows from it: do not hand-format, and after an edit made any other way run `just fmt`. In a harness with no
hook, format before the gate. Either way the gate is what guarantees the result.

## Quiet by default

A passing check should cost almost nothing to read, and a failing one should show the failure and little else. Give
each command in the recipes the flags that do this: quiet builds, one line per lint finding, file names instead of
diffs from the format check (the fix is `just fmt`, so the diff is noise), short tracebacks and a stop at the first
failing test where the runner allows it. The language page gives the flags for its tools; a flag's spelling can
change between major versions, so confirm it against the installed one. Judge the result by what a clean
`just verify` prints: a few lines.

## Lint, versions and ignore lists

- **A lint finding is an error in the gate.** Warnings nobody has to fix pile up until the output is unreadable. A
  rule that does not suit the project is changed in the configuration file, with the reason where the project
  records its decisions; a suppression on one line carries a comment saying why.
- **The linter does not format.** Layout rules belong to the formatter alone: two tools with opinions about the same
  line fight over it.
- **Pin the versions**: a toolchain file, a lockfile, dev dependencies. A formatter's output changes between
  versions, so an unpinned one makes two machines disagree about the same file.
- **Ignore lists** name what the formatter and the linter must not touch: generated files, lockfiles, build output,
  vendored copies, and prose where the project keeps its own line breaks. Vendored skill pages are copies of another
  repository's files: reformatting them where they are vendored turns every later update into a conflict.

## An existing repository

Read what is there first: configuration files, recipes, the hook, what the gate runs. Keep it, fill in only what is
missing, and report what you kept. Where a language has no formatter at all, adding one reformats the whole tree
the first time it runs. That is the user's decision, not a side effect of setup: ask. If the answer is yes, the
reformat is one commit that contains nothing else, and it is recorded where the project's history tools can be told
to skip it (for git, a file of revisions for blame to ignore). A reformat mixed with a change cannot be reviewed as
either.

## Shell scripts

A repository with scripts gets both tools: `shellcheck` on every script, and `shfmt -i 4 -ci` (four spaces, `case`
branches indented), with `-w` to write and `-d` to check. The hook script and the gate's own scripts are scripts too.

## Verify the setup

- Format the untouched tree: nothing changes. If files change, the configuration differs from the one the code was
  written under, which is the existing-repository question above.
- Misformat one line in a scratch edit: the hook, or `just fmt`, puts it back. With the hook bypassed, `just check`
  fails and names the file.
- Introduce one lint finding: `just check` fails on it.
- A clean `just verify` prints a few lines.

Undo the scratch edits afterwards.

## What to deliver

Follow the request. Asked only for a plan, give the files you would write, the ones you would keep and the decisions
that are the user's, and stop. Otherwise do the setup and say what was written, what was kept because it existed,
what was verified by running it and what was not. The tools of each language are in its own page, if it is inlined
too: `rust/setup/formatter-linter-setup.md`, `js/setup/formatter-linter-setup.md`,
`python/setup/formatter-linter-setup.md`. The whole procedure around this step is `general/setup/repo-setup.md`.
