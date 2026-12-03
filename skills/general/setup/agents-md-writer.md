# AGENTS.md writer

Use when a repository's rule file for agents (`AGENTS.md`, or `CLAUDE.md` where that is the name in use) is written
for the first time, or sections are merged into one that exists: at set-up, after skills were installed or changed,
or when the repository gains a language.

The file is read at the start of every session, so every line costs attention on every task and a wrong line
misleads every time. It carries what cannot be seen from the code: the rules, where things go, which command proves
the work is done, and which lens to apply to which change. The section order and values here are our defaults; an
existing file's own rules outrank this page. Keeping the file true afterwards is `general/meta/rule-file-improver.md`,
if it is inlined too.

## Scope

The rule file the request names; otherwise the root one. Writing it changes no code, command or configuration: where
those differ from what you would write, the file says what is true and you list the difference.

## The sections, in this order

1. **Header.** One paragraph: what the repository is, and the one or two facts to know before touching it (the
   platform it targets, what it must never do). A status line with its date. No history.
2. **Taking a request.** The text below, as given.
3. **Docs.** Where documents live, what each kind holds, and when one must be added or updated; then the
   troubleshooting table, from a kind of problem to the document to read first. The table is what saves a session
   from reading everything.
4. **Layout.** One line per folder or file an agent must know: what lives there and where new code goes. Not a
   directory listing: `tree` gives that.
5. **Commands.** A table from task to command, the gate marked as the one to run before saying work is done.
6. **Skills.** Built from the pages installed (below).
7. **Tools.** What is installed and what to use each for (below).
8. **Formatting and lint.** That a hook formats on edit, the formatter and its configuration file per language, and
   that a rule is changed in the configuration, not silenced in place.
9. **Rules.** What cannot be seen from the code, each with its reason and, where a decision was recorded, the id of
   its entry in the decision log. A reason lets the reader judge the case the rule did not foresee.

Sections particular to the project (an architecture rule, a platform matrix) sit after Layout: the rule and a
pointer to the document that holds the detail.

## Taking a request

This section goes into every rule file in these words:

```markdown
## Taking a request
For every request, identify:
- **Context:** What the user is working on.
- **Goal:** What needs to be achieved.
- **Constraints:** Scope, technical limitations, and preferences.
- **Acceptance Criteria:** How success will be verified.

Treat these components as an internal task specification, not a mandatory output format.
Do not invent requirements. Ask for clarification when ambiguity materially affects implementation.
```

The wording is fixed: do not weaken it into advice or widen it into a required report.

## The skills section

It tells an agent which page to inline for which change, and names only pages that are installed: a path that leads
nowhere costs more than a lens that is missing.

- **What a skill is**, in two sentences: a page of guidance pasted into a prompt and applied in the session;
  nothing launches it. The pages are copies: they are changed in the library and installed again, not here. Point
  at the index of what is installed.
- **One lens, two pages.** A page in the general folder and the page at the same path in a language folder belong
  together: `skills/general/code-reviewer.md` with `skills/rust/code-reviewer.md`. In a repository with two
  languages, the supplement is the one for the side the change is on; a change that crosses the boundary takes both.
- **Every piece of work**: the must-haves, each with the supplements of this repository's languages.
- **By what the change touches**: a table from a kind of change, in the repository's own terms ("a request handler",
  "anything in the lock-free folder"), to the pages to add. One row per installed group, no row for a group that is
  not installed. Replace a generic phrase with the repository's own wherever you can name the folder or the type.
- **The closing line**: the rule file outranks every skill page.

When the selection changes, rebuild the section from what is installed instead of patching it by hand.

## The tools section

The user guarantees these on every machine an agent works on, so the file states them as available and does not ask
anyone to check or install. Each line exists because the default habit costs tokens or produces a wrong result.
Write only the lines for this repository's languages.

| Tools | What the file says | What it saves |
|---|---|---|
| `rg`, `fd` | search contents with `rg`, find files with `fd` | they skip ignored files: no build output in the results |
| `jq`, `yq` | read one field of JSON, YAML or TOML | a manifest or lockfile is long; the answer is one line |
| `bat`, `tree` | a line range of a file; two levels of a directory | reading a whole file or tree for one fact |
| `git --no-pager diff --stat` | the list of changes first, then the file needed | a whole diff read for one hunk |
| `just` | every workflow through its recipe | flags and configuration are the gate's; quiet output is built in |
| `shellcheck`, `shfmt` | on every shell script | a quoting bug found by reading |
| `fzf`, `delta` | for a person at a terminal; a script uses `fzf --filter=<text>` | a prompt that waits for nobody |
| `sccache`, `mold` | set by the Justfile, never written into a manifest (`mold`: unix, not Apple) | flags leaking into cross builds |
| `zig`, `cargo-xwin` | check the other targets; "builds" or "type-checks" unless its tests ran | "works" claimed for what never ran |
| `uv`, `ruff` | Python only through `uv run`, `uv add`, `uv lock`; `ruff` formats and lints | a second environment, a second style |
| `node`/`npm`, `prettier`, `eslint`, `tsc` | `npm ci`; the tools run from the repository's `node_modules` through `just` | a formatter version that differs from the gate's |
| `biome` | only where the repository already has its configuration | two formatters rewriting each other |

## Commands, formatting, rules

- A command is written exactly as it is run, and you ran it. If the gate needs something (a kernel version, access
  to a private dependency), the line after the table says so.
- Say once that the recipes keep their output short on purpose, so nobody removes the quiet flags to "see more".
- Formatting: the agent writes code and the hook lays it out; after an edit made through the shell, `just fmt`. The
  values named in the file are read from the configuration files, not from this page.
- Rules: bold the rule, then the reason. A user decision is marked as theirs, with its date.
- Two workflow rules are our default in every rule file: commit at every successful phase without being asked
  (tag and push still wait for the user), so a finished phase cannot be lost; and close each phase before the next
  (merge locally, remove its worktree and branch, remove what its checks left behind, check the free space),
  because nothing else prunes those and a full disk fails in ways that look like bugs. `general/phase-closeout.md`,
  if it is inlined too, is the procedure. An existing file that says commits wait for the user keeps its rule.

## Merging into a file that exists

Keep the user's rules in their words and their order. Add the sections that are missing; where a generated line and
an existing rule disagree, the existing rule stands and the difference goes to the user as a question. Never replace
a section wholesale. Rewording, reordering or deleting something they wrote is their decision. Leave no generated
sections file behind once it is merged.

## Before it is done

Run every command and open every path the file names, including each skill path. Search for leftover `TODO(setup)`
markers. Then read it top to bottom as a session starting cold: it should take about a minute. A section that has
grown past a screen keeps its rule and a pointer, and its detail moves to a document.

## What to deliver

Follow the request. Asked to assess or outline, give that and stop. Otherwise write or merge the file and say: what
was added, what was kept as it was, which lines you could not verify and why, and what you asked the user.
