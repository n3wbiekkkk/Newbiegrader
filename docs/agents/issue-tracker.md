# Issue tracker: GitHub

Issues and specs live in GitHub Issues for `n3wbiekkkk/Newbiegrader`.
Use the `gh` CLI with `--repo n3wbiekkkk/Newbiegrader` to select this repository explicitly.

## Conventions

- Create: `gh issue create --repo n3wbiekkkk/Newbiegrader --title "..." --body-file <file>`.
- Read: `gh issue view <number> --repo n3wbiekkkk/Newbiegrader --json number,title,body,labels,comments`.
- List: `gh issue list --repo n3wbiekkkk/Newbiegrader --state open --json number,title,body,labels,comments`; add label/state filters as needed.
- Comment: `gh issue comment <number> --repo n3wbiekkkk/Newbiegrader --body-file <file>`.
- Label: `gh issue edit <number> --repo n3wbiekkkk/Newbiegrader --add-label "..."` or `--remove-label "..."`.
- Close: `gh issue close <number> --repo n3wbiekkkk/Newbiegrader`.

Write multiline bodies to a temporary UTF-8 file and pass `--body-file`; preserve literal text and newlines.
Follow current task authorization and repository rules for external writes. This configuration alone does not authorize publishing issues or comments.

## Pull requests as a triage surface

**PRs as a request surface: no.**

GitHub shares issue and PR numbers. Resolve the resource type before acting on a bare `#number`.

## Skill terminology

- "Publish to the issue tracker" means create a GitHub issue.
- "Fetch the relevant ticket" means read the corresponding issue and relevant comments.

## Related work and dependencies

Use native GitHub sub-issues and issue dependencies when available. Otherwise put
`Part of #<parent>` and `Blocked by: #<number>` near the top of issue bodies, and
maintain the parent's task list. A dependency is satisfied only when its blocking issue is closed.
For a wayfinding map, record Notes, Decisions-so-far and Fog in the parent issue;
select open, unassigned, unblocked child tickets in map order. Apply that skill's
configured labels when available rather than inventing a second label vocabulary.
