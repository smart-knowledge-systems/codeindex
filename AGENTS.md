# AGENTS.md

Read `README.md` for the commands and `SPEC.md` for the design. This file holds repo directives. Follow the developer's instructions where they differ. If a directive prevents the task, flag the conflict before breaking it.

Prefer the smallest model that makes correct behavior unsurprising. Design the data and types first. Keep CLI and MCP behavior aligned when they expose the same operation.

## Protect live state

1. Stop only processes you started, using a PID or process group captured at spawn. Never discover a process to kill by matching a name, path, or worktree string.
2. Never start a server against live T3 userdata, open it for writing, or clean it up.
3. Never write to the primary checkout's index, the global cidx config, or the shared Postgres store. Use scratch repositories and databases for tests and experiments. Run a full reindex only when the developer asks.
4. The Git stash is shared across worktrees. Read committed content with `git show HEAD:<path>` and use a work-in-progress commit if you need to set your work aside. Leave the hooks path alone.

## Worktrees and checks

- Work only in your assigned worktree. Address it by absolute path. Keep scratch material in the system scratch directory and out of commits.
- Run the workspace checks in `README.md` before pushing. Use scoped Cargo tests while iterating and wait for every required check to finish before handing off work.
- Keep `Cargo.lock` committed and check it with `--locked`. Change dependencies only when the task needs them. Fix issues that Clippy reports. A narrowly scoped exception identifies the lint and explains the reason.
- If a check may outlast one tool call, start it through the harness and wait for its result in the same turn. A queued check is still running. Use the process group captured at spawn if a run needs stopping.
- A claim about a tool or dependency needs the command and observed result. Mark it unverified when you cannot verify it.

## Policies

Read the relevant policy before editing in its area. The active policies are [functional programming](docs/policies/functional-programming.md), [logging](docs/policies/logging.md), [testing](docs/policies/testing.md), and the comments directive below. Change a policy only at the developer's request.

### Comments

Good code explains itself. Make names, small functions and named constants carry what the code does, and rename until it reads without a comment. Keep a comment for a decision that someone could reasonably reverse and thereby break a guarantee, such as security ordering, a pinned value, a platform quirk, or a deliberate break from convention. Keep the reason to a line or two. Do not narrate control flow, restate a name or type, add section banners, or leave commented-out code. Lint and compiler directives keep their reason text. Trim low-value comments in code you edit when it helps readability.

## Test fixtures

Use synthetic fixtures with the same shape as the data under test. Keep private projects and real logs out of fixtures. Never run tests from Git hooks, `rebase --exec`, or `bisect run`, where inherited Git environment variables can point test commands at the real repository.

## Hit every surface

Before handoff, check and report which surfaces apply.

- Entry points. Check the CLI, MCP, and any shared operation they call.
- Consumers and backends. Check SQLite, Postgres, repository scopes, and cloud clients when reached. Storage changes need paired numbered SQLite and PostgreSQL migrations and verification against both backends.
- Reverse states. A capability that creates state needs a way to see, remove, or recover it.
- Agents and docs. Check whether a user or agent can reach the operation and whether existing guidance still applies.

## Documentation and wording

Code, comments, docs, commit messages and PR text stand on their own for a reader with this repository. Keep session references, agent names, temporary files, and review identifiers in the planning or PR record. Keep Markdown paragraphs on one line and use headings for titled sections. Reserve `docs/` for decisions, cross-cutting constraints, and traps a maintainer would miss in the source. Update affected guidance with the behavior it describes. Keep implementation plans and other working material in the owning planning note.

## Commits and PRs

- Run `gh auth switch --user smart-knowledge-systems` before Git operations. Never commit directly to `main`. Use the branch's related base for any PR. The Rust rewrite starts at `rewrite/rust` and has independent history from `main`.
- Commit each completed concern. Use `type(area): summary` with a lowercase imperative summary that names the concrete behavior or symbol. Put the reason and verification in prose wrapped at 72 columns when a body helps. Include a `Co-Authored-By:` trailer naming the model. Keep mechanical churn in its own commit.
- Open a PR only when asked and land only with authorization. Keep changes small, and prefer independent branches over stacks when practical. Review a stacked change against its parent. Keep the commit sequence buildable when practical.
- Record reasoning in commits, decisions and open questions in the PR body, and findings and outcomes in PR comments. Confirm the checks and approvals apply to the head and base being landed. Fix failed checks or get explicit developer authorization before bypassing them. Never approve on the developer's behalf.
- Revert on a new branch if a shipped change needs undoing and a fix is unclear. Destructive migrations or data rewrites need explicit approval and verification on the exact landing tree. The developer runs destructive statements such as `DROP`.
- Use the harness PR watch when asked to babysit a PR. Verify each finding against the source before changing code.

## Reviews

Use the item's review level. Low review uses one independent read-only pass. Standard review uses a parallel first pass, validation and fixes, a second pass over the full change, and a check of the fixes when a significant defect was found. High review, including a one-way door, also needs full verification against the exact landing tree and developer approval. Record any change to the review level in the PR.

- Reviewers read the diff and follow affected callers, tests, docs, and entry points. Each finding identifies file and line, severity, failure scenario, and evidence. P1 covers a broken primary path, data loss, security flaws, or build and landing failures. P2 covers an incorrect reachable path or missed surface. P3 covers a maintenance trap, misleading doc or missing meaningful test. P4 covers a nit.
- Validate findings against the reviewed source, deduplicate them, and record what was fixed or dismissed in one PR comment per round. Add a regression test only where the testing policy calls for one. Keep fixes as separate commits during review. Consolidate your own fixups before landing only if the PR workflow permits rewriting and the final head receives fresh checks and approvals.
- Escalate significant findings that persist after repeated rounds to the developer. Revisit the design when fixes keep exposing new problems at the same seam. Make checks fail closed where an incorrect pass would cause harm.

## Agent teams

Use agent teams for multi-file, cross-layer or parallelizable work. Assign each shared interface, migration number and long shared document to one owner. Teammates edit their assigned files and send findings about shared work to its owner. Report in five lines or fewer with branch or PR, status, checks and any blocker. See [Agent workflow](docs/agent-workflow.md) for coordination, review and handoff.
