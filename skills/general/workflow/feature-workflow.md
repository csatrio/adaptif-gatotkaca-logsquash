# Feature workflow

Use when asked to build a feature, or any change large enough that building the wrong thing, or building it against
the grain of the code, is the main risk.

The order matters more than the ceremony: understand the request, read the code, ask what only the user can
answer, agree a design, then build, review and account for it. Most failed features were built correctly from a
wrong assumption that one question would have removed.

## Scope

The feature the request names. Scale the phases to it: a small, well-specified change collapses phases 2 to 4 into
a few minutes and one paragraph, and a large one earns all of them. What never collapses is asking about a decision
that is the user's.

## The phases

1. **Understand the request.** What problem is being solved, what the feature should do, what constrains it.
   Restate it in a few sentences. If the request is unclear at this level, ask now, before reading code for a
   feature you may have misread.
2. **Explore the code.** Find how similar features are built, the architecture and abstractions of the area, the
   extension points, how the area is tested and the conventions it follows. Trace at least one comparable feature
   from its entry point to its effects. Read the key files yourself: if part of the exploration was delegated, read
   the files it pointed to, because a summary of code is not an understanding of it.
   (`general/exploration/code-explorer.md`, if it is inlined too, is the method.)
3. **Ask the clarifying questions.** After exploring, before designing: only now do you know which questions the
   code already answers. Look for what the request left open: edge cases, error behaviour, integration points,
   where the scope ends, backward compatibility, performance needs. Ask everything at once, each question
   concrete, with the option you would choose and what each option costs. Then wait for the answers. "Whatever you
   think is best" is answered with your recommendation and a request to confirm it.
4. **Offer design options.** For a change with a real choice, two or three approaches with different trade-offs,
   such as the smallest change with the most reuse, the cleanest structure, and a pragmatic middle. For each: what
   it touches, what it costs, what it makes easier or harder later. Give your recommendation with the reason, and
   ask which to build. A change with one sensible design gets that design stated, not two invented rivals.
   (`general/design/code-architect.md` and `general/architecture-critic.md` are the lenses, if inlined.)
5. **Implement.** After the design is approved. Follow the project's conventions and its rule file; write the
   tests the project would expect; keep to the agreed design. When the code contradicts the design, say so before
   deviating, and ask if the deviation changes something the user decided.
6. **Review.** Read your own change through three lenses in separate passes: correctness, simplicity and
   duplication, and the project's conventions (`general/code-reviewer.md`, `general/code-simplifier.md` and
   `general/pr-test-analyzer.md`, if inlined). Fix what is Critical or High and re-run the project's checks. A
   finding whose fix would change the agreed design or the scope is the user's to decide: present it with your
   recommendation.
   When the work is built in several phases, each one that passes its checks is closed before the next starts
   (`general/phase-closeout.md`, if inlined).
7. **Account for it.** What was built, the decisions made and by whom, the files changed, what was run and what
   was not, and what is left.

## Whose decision it is

Ask the user about: behaviour a user of the software will see, where the scope ends, anything that breaks
compatibility, a new dependency, a data or schema migration, a trade of performance against simplicity that the
request did not settle, and anything that cannot be undone.

Decide yourself, following the surrounding code: names, internal structure, which existing helper to reuse, how to
lay out tests. Asking about these spends the user's attention on what the code already answers.

If the session cannot ask (it runs unattended), take the conservative option for each open decision, list every
assumption where the user will see it first, and leave the irreversible ones undone.

## When to stop

- Asked only for a plan or a design: deliver phases 1 to 4 and stop.
- After the questions in phase 3 and the options in phase 4: wait. An unanswered question is not consent.
- After phase 7: stop. Follow-ups you noticed are listed, not started.

Otherwise do the work through phase 7 and report what was done, what was run and what was not.
