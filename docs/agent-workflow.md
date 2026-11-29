# Agent workflow

`AGENTS.md` holds the directives. This page describes how to coordinate parallel work, review changes, and verify a landing.

## Parallel work

One orchestrator owns the batch, dispatches work, coordinates review and verifies the handoff. A sprint is a batch of related changes. Give each independent concern its own branch. Keep dependent work in order, and assign shared interfaces and long documents to one owner. Land shared types and contracts before dependent branches. Assign migration numbers at dispatch, settle shared lint and format configuration before branching, and notify affected teammates when either changes. Put lockfile changes last when branches share the same dependency inputs.

Give each teammate its branch base, file ownership, expected work and checks. Keep the worktree assigned by the harness. A teammate sends observations about a shared seam to its owner. If work needs a shared server, the orchestrator starts it, records how it was launched, and stops only its captured process group or harness session.

Teammates run the workspace formatting and lint checks from the README and the tests they reach. The orchestrator verifies the combined result. A teammate waits for the actual exit status before handoff, even if the check spent most of its time queued. A blocker report includes the command and relevant output. When reproducing a regression, run the new case against the old behavior and record the failure alongside its result on the fix.

## Planning and handoff

Keep active plans and open work items in the project's Notes when available. Plans record current state, what waits on whom and the next action. Log dispatches, handoffs, review verdicts and landings, then update the summary to reflect the current state. Keep completed outcomes in the record and move unresolved items into their own notes before settling the plan. Leave PR records to the PR tools.

A work item records its scope, dependencies, expected review level and branch while active. Use linked PR state to determine whether the branch is in review or landed. Keep scratch research and local test artifacts outside the worktree. A teammate's handoff identifies the branch and head, the PR if one was authorized, checks run, any planning note updated and the blocker if any. Push or open a PR only when authorized.

When the batch finishes, run the workspace checks on its combined tip, compare any planned measurements against the original baseline, and record the landed changes, outcomes, open questions and follow-ups. Remove only a batch-created worktree that is clean and has no remaining work.

## Review rounds

Record the intended base and reviewed head SHA before dispatch. Review the commit range in the branch's existing worktree by reading Git objects at those SHAs. That keeps each review tied to the exact code even when the author is working in the same checkout. Give reviewers the severity scale from `AGENTS.md`, the changed surfaces, and the specific failure direction that matters, such as accepting an incompatible index or treating an incomplete indexing run as current.

For low review, run one independent read-only pass. For standard review, run a parallel first pass with distinct angles, validate and deduplicate findings, then run a fresh pass over the full branch at the fixed head. If that pass finds a P1 or P2 issue, review the fixes again. Run the full workspace checks at the final reviewed head. For high review, complete standard review, run full verification on the exact landing tree, and wait for developer approval.

Record each round's reviewed range, findings and disposition in the PR. Give fixes to the author when practical. Open a fresh review with the new head and the relevant fixes after changes. If substantial findings persist, record them for engineer review. Keep the review record with the PR and preserve meaningful commits when consolidating fixups.

## Verify the landing tree

Use the actual PR base. Changes targeting the Rust rewrite use `rewrite/rust` or a related branch. A PR targeting the TypeScript history uses that history's base. Verify related history before combining branches.

For an ordinary PR, check the proposed merge against the current base before declaring it ready. For a one-way door, fetch both refs, record both tips, and build the exact proposed merge tree with `git merge-tree --write-tree <base-sha> <head-sha>`. A conflict ends verification until the branch is fixed. When checks need a checkout, create an ephemeral merge commit with that tree and both parents, then run the workspace checks from the README in an isolated checkout of that commit. Use scratch resources for both database backends when storage is involved. Keep temporary refs local and leave the primary checkout alone.

Record the verified tree ID, both parent SHAs, the checks and their outcomes in the landing record. If either ref changes, rebuild the proposed tree and rerun the applicable checks. Follow the harness's configured PR tools and approval rules. When a gate spent its budget queued without running, record that it did not verify the change and rerun it when capacity is available.
