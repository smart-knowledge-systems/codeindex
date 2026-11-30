# cidx

Rust rewrite of codeindex, a semantic search engine for codebases. See [SPEC.md](SPEC.md) for the retrieval and storage design.

```sh
cargo run -- chunks src/main.rs
```

`chunks` accepts one supported UTF-8 source or documentation file and prints JSON. Gemlet measures each window with the EmbeddingGemma 2 document prompt. The default limit is 2048 tokens, including the prompt and special tokens. Use `--max-tokens` to set a smaller budget. Every language supported by the original cidx parser uses native Tree-sitter declaration boundaries. Markdown and MDX use section headings. Content outside a recognized declaration or section, including imports and comments, remains searchable as filename-titled `text` chunks. Text chunks prefer line boundaries. Long inputs can split at UTF-8 boundaries.

The first window of a declaration or section uses its name as `document_title` when it fits the title budget. Oversized titles fall back to the filename or an empty title. Text windows keep the filename title unless it leaves no room for source text, and then use an empty title. Continuation windows can use the declaration's signature when the budget leaves enough room. Markdown section titles include their ancestor headings when the full path fits. Each window reports its exact `tokens` count. The report's `tokenizer_sha256` identifies the exact tokenizer JSON, including when Gemlet discovers it from a local model cache.

Byte ranges are zero-based with exclusive ends. Line ranges are one-based and inclusive. `declaration_start_byte` groups windows from the same declaration or section and is omitted for text chunks. Nested code declarations can overlap. For example, a Rust `impl` block or `mod` item is one declaration and each function, `const`, or `static` inside it is another. Markdown sections stop before their first child section and report a `heading_level` from 1 to 6. The report's `has_syntax_errors` and each structured window's `declaration_has_syntax_errors` identify parser recovery. A budget too small for a source character and its document prompt fails the command.

Gemlet uses the tokenizer from the verified cidx cache or a local Ollama or Hugging Face cache. Use `--model-dir <path>` to choose a store or snapshot, or `--tokenizer <path>` to supply only the tokenizer JSON. The command does not load inference weights or require MLX.

## Model cache

```sh
cidx model fetch [--name NAME] [--version VERSION] [--base-url URL] [--max-bytes BYTES]
cidx model status
cidx model verify
```

`fetch` defaults to `embeddinggemma-2/1` and requests `https://cdn.fugl.dev/models/<name>/<version>/manifest.json`. Set `--base-url` or `CIDX_MODEL_BASE_URL` to the URL prefix before `<name>/<version>`. The flag takes precedence. Use HTTPS or an HTTP loopback address for a local fixture. Weights are pending publication and the default CDN hostname is not live yet.

Fetch trusts whatever manifest the configured host serves. TLS protects the transfer, and the size and SHA-256 checks make the cache match that manifest. Nothing signs the manifest, so these checks provide integrity, not proof of who published the model. Set `--base-url` only to a host you trust. HTTPS certificates are checked against the Mozilla roots bundled with cidx, and the operating system trust store, including locally installed or enterprise certificate authorities, is not consulted. Redirects are refused. HTTPS fetches use the first valid proxy URL in `ALL_PROXY`, `HTTPS_PROXY`, or `HTTP_PROXY`, each read in upper and then lower case, and skip hosts listed in `NO_PROXY`. Loopback HTTP fetches ignore proxy variables.

The manifest is a JSON object with a nonempty `files` array. Each entry gives the file's slash-separated relative `path`, byte `size`, and 64-character hexadecimal `sha256`. This manifest describes one empty file.

```json
{"files":[{"path":"example.bin","size":0,"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}]}
```

Serve files relative to the manifest, using an Ollama store or Hugging Face snapshot layout that Gemlet can load. The manifest is limited to 1 MiB and each path to 1024 bytes. Its files may total at most 32 GiB. Set `--max-bytes` or `CIDX_MODEL_MAX_BYTES` to change that limit, and the flag takes precedence. Fetch refuses to start when the cache's file system has less free space than the manifest total, or when the platform cannot report free space. Path components use ASCII letters, digits, periods, underscores, or hyphens and cannot be `.` or `..`. Names and versions begin with a lowercase ASCII letter or digit and use the same character set in lowercase. The root names `manifest.json` and `.verified` are reserved in any letter case, and two paths or parent directories cannot differ only in letter case.

Verified versions are cached under `<data-dir>/models/<name>/<version>`. The data directory defaults to `$XDG_DATA_HOME/cidx` or `~/.local/share/cidx` on Linux and `~/Library/Application Support/cidx` on macOS. Set `CIDX_DATA_DIR` to override it. `status` and `verify` report each cached version's path and integrity as JSON. `verify` also exits unsuccessfully if any cached version fails its checks or no version is cached. Every entry in a version directory must be listed in its manifest, so an extra file such as a Finder `.DS_Store` fails verification. Remove the directory of a corrupt version reported by `status` and run `fetch` again to recover it. `status` also lists `.fetch-*` staging directories with `"staging": true`. One left by a killed fetch can be removed once all fetches have stopped. `verify` does not count staging directories as failures.

Without `--model-dir`, chunking, indexing, and CLI and MCP search use the verified default cidx model when present and look in Ollama or Hugging Face caches when absent. Fetching the default model therefore changes the model these commands load. An index built with an Ollama or Hugging Face model refuses the cached model, and the error names the model source that was loaded. Pass that index's model to `--model-dir`, in the MCP server's launch arguments for MCP, or run `cidx index --replace-model` to rebuild the index with the cached model. Chunking checks the SHA-256 of the tokenizer it loads against the verified manifest. Indexing and search trust a verified file when its size and modification time match the values recorded at fetch, and hash any file that differs. When that hash passes, they record the file's new modification time in the marker so later loads skip it, and they warn and still load if the marker cannot be rewritten. This load-time check detects missing and unlisted entries, size changes, and content changes that also change the modification time. It does not detect a same-size change that keeps the recorded modification time, such as bit rot, a restore or copy that preserves modification times, or a file replaced and then reset with `touch -r`. `cidx model verify` hashes every file. Run it after restoring or copying the cache and periodically. When a load-time check detects a problem, the command stops instead of loading the model. If the default version cannot be located or opened, for example when the home directory is unknown, access is denied, or the version entry is not a directory, the commands warn on stderr and fall back to discovery. An unopened cache selects no model, and the index's model check still rejects a discovered model that differs. A cache that opens but fails verification has selected a model whose files are wrong, so loading stops instead of switching models. Pass the path from `model fetch` to `--model-dir` to select another compatible version.

## Repository scan

```sh
cargo run -- scan [DIRECTORY]
```

`scan` defaults to the current directory and reports eligible paths and byte counts. It recognizes the original repository walker's extensions case-insensitively, including TypeScript, JavaScript, Python, Rust, Go, Java, C, C++, C#, Kotlin, Swift, Ruby, PHP, Lua, Scala, Markdown, and MDX. It also accepts Zig and Elixir from the original single-file extractor and extensionless names such as `Makefile` and `Dockerfile`. The Rust walker excludes extensionless dotfiles such as `.gitignore`, `.editorconfig`, and `.dockerignore` from indexing to reduce configuration noise and the chance of indexing secrets.

The scan is local and read-only. It reports entries skipped for credential filenames or contents, binary or invalid UTF-8 data, or sizes above 512 KiB. Credential findings name the matching rules. Detection uses format and value heuristics.

The walker applies soft build and dependency defaults, then `.gitignore` files from the root down, then the root `.indexignore`. Use `.indexignore` negations to override ignore rules and reopen an excluded directory before including files in it. Entries named `.git`, local index databases, sensitive paths including the `.ssh`, `.aws`, and `.kube` directories, and symlinks are excluded independently of ignore negations. A scan root inside a `.git` directory is rejected. Ignore rules apply from the selected directory down. Git-local and global excludes are outside that rule set. Read errors, invalid ignore rules, and non-UTF-8 candidate paths fail the scan.

## Commit subjects

```sh
cargo run -- commits . --limit 20
```

`commits` reads Git history reachable from `HEAD` and emits a JSON array of full `hash` and redacted `subject` fields, newest first. An unborn branch returns an empty array. A non-repository or non-UTF-8 subject fails the command. Detected credentials and subjects larger than 4 KiB are replaced with `[REDACTED]`. The default limit is 20 commits and `--limit` accepts 1 through 1000. The command reads subjects only and fails if Git returns more than 8 MiB. Pattern-based redaction can miss unlabeled or uncommon credentials.

## Indexing

```sh
cargo run -- index --dry-run .
```

The preview opens entries through directory handles with symlink following disabled, runs the repository scan, tokenizes eligible files, and counts recent redacted commit subjects. It reports the source decisions, tokenizer digest, and totals for chunks, document tokens, and files with parser errors. It needs only the tokenizer and does not write to an index.

On Apple Silicon, build with `mlx` to embed sources with the full EmbeddingGemma 2 model. This requires the local Ollama MLX runtime and the model weights. Use `--model-dir` to select a model store or snapshot. Indexing uses the tokenizer from that model.

```sh
cargo run --locked --features mlx -- index .
cargo run --locked --features mlx -- index . --db /path/to/cidx-rust.db
cargo run --locked --features mlx -- index . --postgres
cargo run --locked --features mlx -- index . --replace-model
```

The `inference` feature without `mlx` selects gemlet's Candle backend. Run `index` from a Git repository or point it at a directory inside one. SQLite defaults to `.cidx-rust.db` under the selected directory. The command writes 768-dimensional embeddings for eligible file chunks and up to 20 recent redacted commit subjects. Empty subjects and subjects exceeding the model's token limit are skipped. The JSON report includes the counts, backend, model fingerprint, and vector dimensions. Eligible files without a grammar are embedded in full up to the 512 KiB file limit, which can cost more than the legacy indexer’s default first 50 lines.

Indexing pins the selected directory and checks its identity before writing. It stages all vectors, chunk text, declaration names and keyword terms in memory before replacing that directory's snapshot in a single transaction. Each 768-element vector takes 3 KiB before row metadata. Embedding and database failures preserve any previous snapshot. The index identifies the snapshot by the canonical directory path and refuses replacement across different backend, device, model fingerprint, or vector dimensions. Indexing reads the stored identity before embedding, so a mismatch fails before any source is embedded. Pass `--replace-model` to replace that directory's stored model identity and its whole snapshot in the same transaction as the new vectors. Other directories in the same index keep their snapshots. Use a separate index to keep the old model's snapshot. Put the database outside the checkout with `--db`, or exclude `.cidx-rust.db` and its `.cidx-rust.db-*` sidecars from Git.

## Index database

```sh
cargo run -- init
cargo run -- init --db /path/to/cidx-rust.db
cargo run -- init --postgres
```

`init` creates or upgrades the versioned Rust index and checks that its snapshot tables and columns are available. Schema 3 stores each chunk's text, its declaration name and a keyword term stream that cidx derives from the path, title, declaration and text. SQLite keeps the chunk text in `embeddings.content` and the term stream as the content of the `embedding_terms` FTS5 table plus its inverted index. PostgreSQL keeps the chunk text in `embeddings.content` and the terms in a `tsvector` column with a GIN index. The index therefore holds a plaintext copy of every indexed chunk, so protect the database like the checkout it indexes. SQLite writes overwrite removed rows and their full-text index entries, and try to checkpoint and truncate the write-ahead log after a write or prune. That checkpoint is best effort: while another connection is reading the database, removed text can stay in the `-wal` file until a later write or prune checkpoints it with no reader active. PostgreSQL leaves removed rows in its data files until `VACUUM` reclaims the space and later writes reuse it. The stored text is at least the size of the indexed source, more where nested declarations overlap. The term stream keeps each identifier beside its split parts, so it can exceed the source size too, and SQLite stores it both as FTS content and in the index, all on top of the 3 KiB per vector. SQLite BM25 computes term statistics across every directory in the database, so indexing another directory into the same database can shift keyword scores. PostgreSQL `ts_rank` uses no corpus statistics. Schema 4 adds a `files` table with each indexed file's path, content SHA-256, chunk count, first-indexed time and revision, coverage columns on `repositories` (the revision, the walker rules as JSON and their SHA-256, the eligible and indexed file counts, and the last full index and update times), and each commit subject's commit time. Times are Unix milliseconds on both backends. An index from an earlier schema upgrades in place. Search refuses snapshots written before schema 3 until `cidx index` rewrites them, and `update`, `status` coverage and `--changed-since` need a snapshot written by schema 4. The upgrade is one-way, and binaries built for an earlier schema reject the upgraded index. To return to such a binary, restore a backup taken before the upgrade, or delete the index, meaning the SQLite file with its `-wal` and `-shm` sidecars or the PostgreSQL `cidx_rust` schema, and run `cidx init` and `cidx index` again. An index written by a development build of schema 3 before its release can have a different shape, and search then fails with a missing column or table error. Delete such an index the same way and run `cidx init` and `cidx index` again. `index` applies the same migrations when it writes. SQLite defaults to `.cidx-rust.db` and rejects databases owned by another application. PostgreSQL reads `CIDX_DATABASE_URL`, requires a Unix-domain socket, and uses a dedicated `cidx_rust` schema. Install pgvector on the server and enable the `vector` extension in the `public` schema, or run initialization with a role that can create it. Schema 3 also needs the contrib `btree_gin` extension in `public`, which lets the keyword index read only the selected directory's entries for a term. It ships with PostgreSQL and is a trusted extension, so any role with `CREATE` on the database can create it.

## Search

```sh
cargo run --locked --features mlx -- search 'parse commit history' --path .
cargo run --locked --features mlx -- search write_sqlite --lang rust --dir src --include-snippet --format pretty
cargo run --locked --features mlx -- mcp --path .
```

Use the same directory, database, and model as `index`. Both commands accept `--db <path>`, `--postgres`, and `--model-dir <path>`. The `inference` feature enables the same commands with Candle. Search queries must fit the model's token budget.

Search ranks chunks with three routes. These are cosine similarity, keyword matches from the index, and exact matches on declared symbol names. Keyword terms split snake_case, camelCase and paths and keep the original word. Query terms also expand through a small table of equivalent words, such as auth and login or delete and remove. Each chunk scores `(1 - w) * max(cosine, 0) + w * keyword`, where `keyword` is the backend's BM25 or `ts_rank` score divided by the query's best keyword score. Files and commits normalize separately, and when no file or no commit matches a keyword, `w` is 0 for that kind so its score is the cosine. The weight `w` rises from 0.2 to 0.7 with the share of query tokens written like code. A file whose declaration the query names exactly gains 1, so it scores at or above 1 and ranks ahead of files without one. Code-shaped query tokens name symbols, and a query of one word does so only when the word is code-shaped, such as `search_sqlite` or `parseCommit`, so a prose word such as `ranking` earns no bonus. A qualified token such as `SearchSession::open` or `lexical.plan` names its last part, and only a declaration of that name in a file that also declares a qualifier or has it as a path segment gains the bonus. `self`, `this`, `super` and `crate` do not count as qualifiers. The exact-symbol route reads the 100 closest declarations of each name. Each file takes its strongest chunk's score and citation. The indexed commit subjects also rank, scaled by 0.5, and appear with `"type": "commit"` and the commit hash as `path`.

| Flag | Default | Effect |
| --- | --- | --- |
| `--top-n <n>` (`--limit`) | 10 | Results to return, from 1 to 50. |
| `--min-score <f>` | 0 | Drops results whose fused score, including any exact-symbol bonus, is below the value. The best keyword match always normalizes to 1, so one cutoff keeps a different share of results for each query. EmbeddingGemma 2 scores unrelated code near cosine 0.6, so a fixed cutoff does not separate relevance across queries. Use 1 to keep only exact symbol matches. |
| `--lang <list>` | all | Languages or extensions, such as `rust,ts` or `.proto`. Excludes commits. |
| `--dir <list>` | all | Repository-relative directory prefixes, such as `src/api,lib`. Excludes commits. |
| `--include-snippet` | off | Adds up to 40 line-numbered lines of the strongest chunk's stored text and sets `snippet_truncated` when it cuts lines. |
| `--explain` | off | Adds the query's terms, symbols, identifier density and keyword weight, and each result's semantic, keyword, exact-symbol and commit-weight components. |
| `--format <f>` | `json` | `json`, `pretty`, or `compact` (`path:line:score`, or `hash:score` for commits). `--pretty` and `--json` are aliases. |

`--changed-since <t>` (MCP `changed_since` or `changedSince`) keeps only files whose current content was first indexed at or after `t`, which is `Nd`, `Nw` or `Nm` before now, a `YYYY-MM-DD` date at UTC midnight, or a `YYYY-MM-DDTHH:MM[:SS[.fff]]` time in UTC or with a `Z` or `±HH:MM` offset. It excludes commits. Without a query, `cidx search --changed-since <t>` lists those files newest first with their `indexed_at` times and needs no model. The index stores commit times, but the legacy `--since` commit filter, `--scope`, `--include-summary` and `--include-skeleton` are not implemented yet. The CLI flags and the MCP options `scope`, `since`, `includeSummary` and `includeSkeleton` fail with the same "not supported yet" error, and the MCP tools reject any other option they do not list.

The CLI and the MCP stdio tools share the same operation and validation. The `search` tool accepts `query`, and the `batchSearch` tool accepts 1 to 10 `queries`. Both take `limit`, `min_score`, `lang` and `dir` as string arrays or comma-separated strings, `include_snippet`, and `explain`. The tools also accept the legacy spellings `topN`, `top_n`, `minScore` and `includeSnippet` as aliases, which their schemas do not list. `batchSearch` embeds each distinct query once and returns `{"results": [{"query", "hits", "truncated"}]}` in request order. Each response reports whether the limit omitted more ranked results. Search reads one snapshot per request and refuses an embedding model that differs from the one that wrote it. The MCP server fixes the repository and SQLite path or PostgreSQL connection settings at startup. Restart it if the checkout moves or is replaced.

### Result shape

JSON output is a breaking change from the legacy cidx array of `filePath` and `finalScore` objects. `search` and the MCP `search` tool return one object with `hits` and `truncated`. Each hit has `type` (`file` or `commit`), `path`, `title`, `start_line` and `end_line` for files, `score`, and the optional `snippet`, `snippet_truncated` and `explain` fields. `batchSearch` returns `{"results": [...]}` with one `{"query", "hits", "truncated"}` object per requested query. Rebuild the legacy shape with `jq`:

```sh
cidx search 'parse commit history' | jq '[.hits[] | select(.type == "file") | {filePath: .path, finalScore: .score}]'
```

PostgreSQL search reconnects to the configured Unix-socket endpoint for each request. If the endpoint is redirected, each connection still has to match the repository and model. Search sets a five-second connection and lock timeout and a 30-second server statement timeout.

## Incremental updates and index health

```sh
cargo run --locked --features mlx -- update . [--files a.rs b.rs] [--commit HEAD]
cargo run -- status . [--json]
cargo run --locked --features mlx -- check . [--json] [--max-stale-files N] [--skip-model]
cargo run -- health .
cargo run -- doctor . [--json]
cargo run -- prune . [--all-roots] [--dry-run] [--json]
cargo run -- install-hook . [--force]
cargo run -- uninstall-hook .
```

All of these accept `--db <path>` or `--postgres` like `index`. `update` hashes every eligible file, re-embeds the candidates whose content differs from the snapshot, removes the rows of candidates that were deleted or are newly excluded, and refreshes the 20 recent commit subjects, embedding only new ones, all in one transaction. The write checks that no other write changed the snapshot after the update read it, and otherwise fails and asks to run the command again; `cidx index` applies the same check. Updates of one Git worktree hold `cidx-update.lock` in its Git directory while they run, so background hook runs after quick commits wait for each other instead of overlapping. With neither `--files` nor `--commit` every file is a candidate. `--files` takes repository-relative paths, and the report lists those that are neither eligible nor stored under `unknown`. A backslash in a path is a name character except on Windows. In addition, `--commit <rev>` adds the files that commit changed against its first parent, with renames treated as a deletion and an addition. When that diff exceeds the 8 MiB Git output limit, the update considers every file and reports `commit_too_large`. Changed paths that are not valid UTF-8 are skipped and listed in `non_utf8_paths`. Each file an update writes records the HEAD revision at the time of the walk, also when `--commit` names an older revision. The report's `unprocessed_files` counts eligible files that still differ from the snapshot afterwards, such as edits, additions or deletions outside the named files. The snapshot's coverage revision moves to that HEAD only when the count is 0, so while files remain unprocessed it keeps the revision at which the snapshot last matched every eligible file. When the eligibility rules differ from the snapshot's, every file becomes a candidate. The rules cover the ignore files and a digest of the credential patterns, so a cidx build with different credential detection also makes every file a candidate. `update` needs a schema 4 snapshot written by `cidx index` under the same model, refuses a different model with the same hint as search, and does not change the model; `cidx index` stays the way to rebuild or to switch models with `--replace-model`. `update`, the MCP `reindexFiles` tool and the hook chunk with the `--max-tokens` budget that `cidx index` recorded, and `update --max-tokens` with a different value fails. A full `cidx index` keeps the first-indexed time of files whose content did not change.

`status` compares the snapshot with HEAD and the working tree and reports its state: `not_indexed`, `reindex_required` (written before keyword search or file tracking, or chunked by a different cidx chunker version), `partial` (the stored files differ from the eligible files the snapshot answers for, or the stored chunk rows differ from the total the file state records), `stale` (files changed, added or removed, or the ignore rules changed) or `current`, with the counts, coverage, model identity and schema version. It lists at most 50 differing paths. A full index, and an update that leaves every eligible file stored, record the walk's eligible count. An update limited by `--files`, `--commit` or `reindexFiles` cannot tell an earlier shortfall from files it was not asked to process, so when it leaves eligible files unstored or removed files still stored, it carries the snapshot's previous difference between that count and its stored files. Files added or removed outside the request therefore show as `stale` working-tree drift, while a snapshot that already held fewer or more files than it answered for stays `partial` until a write stores every eligible file. `check` applies health policies and exits non-zero when a required one fails: `indexed`, `reindex`, `coverage`, `freshness` (warns, like the legacy check, when working-tree files differ from the index or the rules changed, since uncommitted edits are normal between updates; with `--max-stale-files N` it fails when more than N files differ or the rules changed), `model` (loads the configured model and compares its identity; `--skip-model` skips it) and the warning-only `revision`, which reports whether the snapshot last matched every eligible file at HEAD. The legacy summary and skeleton policies have no counterpart because the Rust index stores neither. `health` reads only stored state: schema version, connectivity, counts and the last index and update times. `doctor` checks the Git repository, whether the build can embed, whether a model is cached or discoverable (it loads only the tokenizer), the database, schema and snapshot, and, as an optional check, the hook. `prune` removes the selected directory's chunks that have no file state and its SQLite keyword rows without a chunk. Pass the former path of a directory that no longer exists, with `--db` or `--postgres`, to remove its whole snapshot. `--all-roots` prunes every root in the index the same way and removes the snapshot of each root whose directory is gone. A root counts as gone only when its parent directory still exists. A root whose parent is missing too, as on an unmounted volume, is reported as `unreachable` and kept. A mountpoint directory that stays behind after its volume is unmounted is a present parent, so a root directly inside it counts as gone and `--all-roots` removes its snapshot. Mount every indexed volume before running it. Prune checks paths on the machine where it runs, so on a PostgreSQL index that machines or containers with different file systems share, `--all-roots` removes the snapshots of roots this machine cannot see. Run it only where every indexed root is visible. `--dry-run` runs the same deletions in a transaction it rolls back, so its counts match. Prune requires schema 4; run `cidx init` to upgrade first.

`install-hook` writes `post-commit` in the repository's hooks directory, which its linked worktrees share. After each commit the hook runs this binary's absolute path as `cidx update <directory> --commit <HEAD>` in the background, so the commit returns immediately. `<directory>` is the installed directory's path inside the worktree that committed, so a commit in any worktree updates that worktree's snapshot. The hook passes the install's `--db`, `--postgres` and `--model-dir` options, and without `--db` each worktree uses the default index under its own directory. Each run appends its output to `cidx-post-commit.log` in the committing worktree's Git directory, which can be deleted at any time. With `--postgres` the hook needs `CIDX_DATABASE_URL` in the committing environment. A hook counts as cidx's only when it is byte for byte a script that this or an earlier cidx writes. Reinstalling rewrites such a hook with the new options and restores its executable mode, and a cidx hook with added lines counts as the user's. cidx refuses to replace a hook it did not write unless `--force` is passed, which moves that hook to `post-commit.cidx-backup`. It refuses entirely when `core.hooksPath` is set and prints the lines to add to that hook instead. `uninstall-hook` removes the cidx hook from the default hooks directory even when `core.hooksPath` is set, removes the current worktree's log and restores a backed-up hook. `doctor` reports a hook that is not executable, runs a cidx binary that no longer exists, uses `--postgres` where `CIDX_DATABASE_URL` is unset, comes from an earlier cidx, or is skipped because `core.hooksPath` is set.

The MCP server exposes the same operations. `status`, `check` (with `max_stale_files`) and `health` take the server's configured repository. `reindexFiles` takes 1 to 50 repository-relative `paths`, runs the `update` operation on them with the server's model, and allows at most 5 calls per minute in each server process. When the eligibility rules changed since the snapshot was written, a `reindexFiles` call considers and hashes every file in the tree, embeds each whose content changed and removes each that became ineligible, so it can take as long as a full `cidx update`. `searchChanged` takes `changed_since` and an optional `query` with the search options; with a query it ranks like `search` restricted to those files, and without one it lists them like the CLI.

## Retrieval evaluation

```sh
cargo run --locked --features mlx -- eval --dataset eval/codeindex-0732641.json --path /path/to/corpus --db /path/to/cidx-rust.db
cargo run --locked -- eval --dataset eval/codeindex-0732641.json --results ranked.json
```

`eval` scores deduplicated ranked file paths against a labeled dataset and prints hit and recall at each `--k` cutoff, MRR at 10, index coverage of the labeled files and, in live mode, of the checkout's eligible files, and cold and warm latency as JSON, overall and per query kind. Live mode searches through the same fused operation as `search`, with the default minimum score, and scores only file results. `--results` scores ranked paths that any tool wrote. Partial or unknown coverage, or a live index missing eligible checkout files, exits non-zero after the report unless `--allow-partial` is passed. See [eval/README.md](eval/README.md) for the dataset, the results format, and the benchmark procedure.

## Development

The minimum Rust version is 1.91.

Fresh source builds, including CI, require SSH read access to the pinned gemlet repository on `git.fugl.dev`. The CLI contract tests use a synthetic tokenizer fixture and run without a model cache.

```sh
cargo fmt --all --check
cargo lint
cargo test --workspace --locked
```

`cargo lint` runs Clippy on all workspace targets with the lockfile enforced and warnings denied. Rustfmt uses the 2024 style edition.
