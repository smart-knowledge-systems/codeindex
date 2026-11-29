# AGENTS.md

Read README.md for commands and SPEC.md for the design. Prefer the smallest implementation that preserves behavior. Keep CLI and MCP behavior aligned when they expose the same operation. Storage changes need paired numbered SQLite and PostgreSQL migrations and verification against both backends.

Work in your assigned worktree. Keep scratch files in the system scratch directory. Never write to the primary checkout's index, the shared Postgres store, the global cidx config or live T3 userdata. Use scratch repositories and databases for tests. Never run a full reindex without permission. Stop only processes you started, using their captured PID or process group. Do not change the shared Git stash or hooks path.

Run `gh auth switch --user smart-knowledge-systems` before Git operations. Never commit directly to main. Commit each completed concern using `type(area): summary` and name the model in the `Co-Authored-By:` trailer. Open a PR only when asked. Run the checks in README.md before pushing.

Use agent teams for multi-file, cross-layer or parallelizable work. Keep comments focused on constraints the code cannot express. Keep Markdown paragraphs on one line. Describe changes in terms a reader can understand from this repository.
