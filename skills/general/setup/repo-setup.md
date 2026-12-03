# Repository setup

Use when a repository is to be made effective for agents: a new one is being started, or an existing one has no rule
file, no skills, no shared formatter or no place for decisions, or has gained a language it was never set up for.

A repository that is set up answers four questions before an agent has to ask them: what the rules are (the rule
file), which lens applies to which change (the skills, and only the ones this repository needs), what the code
should look like (one formatter, run for the agent), and where a decision is written down (the documents). The
values named here are our defaults for a new repository. An existing repository's own configuration and rule file
outrank this page.

## Scope

The repository the request names, and only its set-up: the rule file, the vendored skills, the formatter, linter and
hook configuration, the workflow recipes and the document skeleton. Setting up does not fix the code, restructure it
or rewrite documents that exist. What you notice on the way is listed, not done.

## 1. Take the request

Apply the four-part specification to the set-up itself before touching anything. It is your own task
specification, not a report to produce: do not invent requirements, and ask when an ambiguity changes what you
would build.
- **Context**: what this repository is: its languages, the kind of product (a library, a service, an application).
- **Goal**: what "set up" has to achieve here. A new repository needs everything; an existing one may need only the
  skills, or only a rule file.
- **Constraints**: what must not change. On an existing repository that is, unless the user says otherwise: how the
  code is formatted, the rules already written, the commands people already run.
- **Acceptance criteria**: step 8.

## 2. Read the repository before proposing anything

Establish by reading and running, not from memory: the languages and the evidence for each (manifests, sources); the
rule file and what it already says; the formatter and linter configuration that exists, and whether the tree passes
it today; how the build and the tests are run, and whether one command gates "done"; what is documented and where
decisions are recorded; skills already vendored, and from where.

With the academy's script, `scripts/setup.sh detect <repo>` prints the languages with their evidence, what already
exists and a proposed selection; for a repository that does not exist yet, name the languages
(`detect <dir> --lang rust,js`). Without the script, find the manifests (`Cargo.toml`, `package.json`,
`pyproject.toml`) and search the sources for what each lens exists for: `unsafe`, async code, a public surface, input
from outside.

## 3. Choose the skills

Install only what this repository needs. Every inlined page costs attention at every use, and a vendored page that
nobody inlines goes stale while still looking like guidance. The selection has two parts:
- **Languages**: `rust`, `js`, `frontend`, `python`. A language adds its supplements to the general pages.
- **Groups**: `core` is the must-haves for every piece of work; each other group is one purpose (review, design,
  debugging, concurrency, security, ...) across the chosen languages. Baseline groups are proposed always. The rest
  are proposed on evidence: `unsafe` when the sources contain it, `api` when the repository is a library.

The choice is the user's. Put the proposal to them as a question with options: the proposed set first, then a
smaller and a larger one, each with what it costs (pages to keep current against lenses that will be missing). Use a
structured question tool when the session has one. Do not install a group "in case": it can be added the day the
repository needs it. `--add <page>` and `--drop <page>` adjust single pages.

## 4. Install

`scripts/setup.sh apply <repo> --groups <a,b,...>` copies the chosen pages into `<repo>/skills/`, keeping the layout,
and writes `skills/INDEX.md` (each page with its "use when") and `skills/SELECTION.md` (what was chosen, from which
revision, and the command that reproduces it). Run it with `--dry-run` first on an existing repository. `new <dir>
--lang <a,b>` creates the directory, runs `git init` and writes every template. By hand: copy the pages keeping their
paths, write the index from each page's opening line, and record where the copies came from. A vendored page is a
copy: it is changed in the library and installed again, never edited in place. The script also leaves
`skills/update.sh`, which applies the recorded selection again from the library (`--dry-run` shows what would change,
`--pull` fetches the library's latest first). After an update, review the diff and do what it prints as next.

## 5. The rule file

- **None yet**: the script writes `AGENTS.md` from its fragments. Fill in every `TODO(setup)`: what the repository
  is, its layout, its troubleshooting table, its own rules.
- **One exists**: the script never touches it. It writes `skills/AGENTS-SECTIONS.md` with the tailored sections for
  you to merge: keep the user's rules in their words, add what is missing, and ask before replacing or rewording
  anything they wrote. Delete the sections file once it is merged.

Either way it ends up with: how to take a request, the document rules, the layout, the commands, a skills section
built from the pages actually installed, the tools, formatting and lint, and the repository's own rules with their
reasons. The craft is in `general/setup/agents-md-writer.md`, if it is inlined too.

## 6. Formatter, linter, hook and gate

One formatter per language, configured in the repository; a hook that formats each file as it is edited, with the
configuration the gate uses, so the agent never spends a turn on layout; and four recipes: `just fmt`, `just check`,
`just test`, and `just verify` as the one command that gates "done". `apply --config` writes each of these that is
missing and never overwrites one that exists. An existing repository keeps the configuration it has, and each
piece it lacks is the user's decision (below): one they decline is recorded with `apply --decline <file>`, so that
`check` stops listing it, and in the decision log with the reason. Details and values:
`general/setup/formatter-linter-setup.md`, if it is inlined too.

## 7. The document skeleton

`docs/README.md` (the index), `docs/QA.md` (the decision log) and `docs/GOTCHAS.md`. A module's folder is created
when the module gets its first document, not in advance. The first decision-log entries are the ones this set-up
made: which skills and why, which formatter. Documents that already live elsewhere are indexed where they are, not
moved. How the documents are kept afterwards: `general/docs/documentation-hygiene.md`, if it is inlined too.

## 8. Verify

Verify what was set up. A piece the user declined is finished as it is: nothing here is a reason to add a gate,
a hook or a formatter that was not chosen, and a set-up without them is reported as complete, with what was declined.

- `scripts/setup.sh check <repo>` reports nothing left: no `TODO(setup)`, no unmerged sections file, no missing
  piece that was not declined. By hand: search for the marker, and open every path the rule file names.
- The gate, where there is one, passes. Report its real result, including what it does not cover.
- On an existing repository, formatting the untouched tree produces no diff, unless a reformat was decided.
- Every command in the rule file was run and every path opened.
- The hook, where one was set up, works: make a badly laid out edit and confirm the file comes back formatted.

## Decisions that are the user's

Ask, recommended option first, with the cost of each: which groups to install; adopting a formatter on code that had
none (it reformats the whole tree, so it goes in a commit of its own, never mixed with another change); replacing or
rewording anything in an existing rule file; adding a gate where there was none, or changing what an existing one
runs; moving or renaming existing documents.

## New repository or existing one

| | New | Existing |
|---|---|---|
| Evidence for the selection | the languages named and the intended product | what the sources contain |
| Rule file | generated, then filled in | untouched; sections merged by hand |
| Formatter and linter | our defaults | what the repository has; a missing one is a decision |
| Risk to watch | a rule file full of unfilled markers | a set-up that changes behaviour nobody asked to change |

## What to deliver, and when to stop

Follow the request. Asked for a proposal, deliver steps 1 to 3 and stop. Otherwise carry it through step 8 and
report: the selection and the evidence for it, the files written and the ones kept, each decision asked and its
answer, what was run with its result, what is still marked to do, and what you noticed and left alone. Commit only
when asked.
