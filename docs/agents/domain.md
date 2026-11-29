# Domain docs

## Layout

This is a single-context repository:

- `GLOSSARY.md` at the repository root for shared domain vocabulary.
- `docs/adr/` for architecture decision records.

General homeserver infrastructure belongs in its separate repository; it is not another context to scaffold here.

## Before exploring

Read the root glossary if present and the ADRs relevant to the task.
If either is absent, proceed silently; do not create placeholders or suggest creating them upfront.
Domain-modeling work creates them when terminology or decisions are actually resolved.

Continue following `AGENTS.md` and the maintained task-specific documentation;
a glossary or ADR is not evidence of current production configuration.

## Use the vocabulary

Use glossary terms consistently in issue titles, proposals, hypotheses and tests.
When a concept is missing, reconsider whether it belongs in the model or note the gap for domain modeling.

## Conflicting decisions

Surface a conflict with an existing ADR explicitly, identifying the ADR and why
it may need reconsideration. Preserve historical meaning; do not silently override a decision.
