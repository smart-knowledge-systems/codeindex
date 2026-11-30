# cidx

Rust rewrite of codeindex, a semantic search engine for codebases. See [SPEC.md](SPEC.md) for the retrieval and storage design.

```sh
cargo run -- chunks src/main.rs
```

`chunks` accepts one UTF-8 Rust source file and prints JSON. Gemlet measures each window with the EmbeddingGemma 2 document prompt. The default limit is 2048 tokens, including the prompt and special tokens. Use `--max-tokens` to set a smaller budget. Chunking prefers AST boundaries and can split an oversized leaf at UTF-8 boundaries. It reports named functions, methods, trait signatures, structs, enums, traits, unions, and type aliases.

The first window uses the declaration name as `document_title`. Continuation windows use the declaration signature when the budget leaves enough room for it, and fall back to the name when needed. Each window reports its exact `tokens` count. The report's `tokenizer_sha256` identifies the exact tokenizer JSON, including when Gemlet discovers it from a local model cache.

Byte ranges are zero-based with exclusive ends. Line ranges are one-based and inclusive. `declaration_start_byte` groups windows from the same declaration. Nested declaration windows can overlap. The report's `has_syntax_errors` and each window's `declaration_has_syntax_errors` identify parser recovery. A budget too small for a source character and its document prompt fails the command.

Gemlet finds the tokenizer in the local Ollama or Hugging Face model cache. Use `--model-dir <path>` to choose a store or snapshot, or `--tokenizer <path>` to supply only the tokenizer JSON. The command does not load inference weights or require MLX.

## Repository scan

```sh
cargo run -- scan [DIRECTORY]
```

`scan` defaults to the current directory. It reports eligible `.rs` files with repository-relative paths and byte counts. It also reports entries skipped for credential filenames or contents, binary or invalid UTF-8 data, or sizes above 512 KiB. Credential findings name the matching rules. The scan is local and read-only. Detection uses format and value heuristics.

The walker applies soft build and dependency defaults, then `.gitignore` files from the root down, then the root `.indexignore`. Use `.indexignore` negations to override ignore rules and reopen an excluded directory before including files in it. Entries named `.git`, local index databases, sensitive paths, and symlinks are excluded independently of ignore negations. A scan root inside a `.git` directory is rejected. Ignore rules apply from the selected directory down. Git-local and global excludes are outside that rule set. Read errors, invalid ignore rules, and non-UTF-8 candidate paths fail the scan.

## Commit subjects

```sh
cargo run -- commits . --limit 20
```

`commits` reads Git history reachable from `HEAD` and emits a JSON array of full `hash` and redacted `subject` fields, newest first. An unborn branch returns an empty array. A non-repository or non-UTF-8 subject fails the command. Detected credentials and subjects larger than 4 KiB are replaced with `[REDACTED]`. The default limit is 20 commits and `--limit` accepts 1 through 1000. The command reads subjects only and fails if Git returns more than 8 MiB. Pattern-based redaction can miss unlabeled or uncommon credentials.

## Indexing

```sh
cargo run -- index --dry-run .
```

The preview opens entries through directory handles with symlink following disabled, runs the repository scan, tokenizes eligible Rust declarations, and counts recent redacted commit subjects. It reports the source decisions, tokenizer digest, and totals for chunks, document tokens, and files with parser errors. It needs only the tokenizer and does not write to an index.

On Apple Silicon, build with `mlx` to embed sources with the full EmbeddingGemma 2 model. This requires the local Ollama MLX runtime and the model weights. Use `--model-dir` to select a model store or snapshot. Indexing uses the tokenizer from that model.

```sh
cargo run --locked --features mlx -- index .
cargo run --locked --features mlx -- index . --db /path/to/cidx-rust.db
cargo run --locked --features mlx -- index . --postgres
```

The `inference` feature without `mlx` selects gemlet's Candle backend. Run `index` from a Git repository or point it at a directory inside one. SQLite defaults to `.cidx-rust.db` under the selected directory. The command writes 768-dimensional embeddings for eligible Rust chunks and up to 20 recent redacted commit subjects. Empty subjects and subjects exceeding the model's token limit are skipped. The JSON report includes the counts, backend, model fingerprint, and vector dimensions.

Indexing pins the selected directory and checks its identity before writing. It stages all vectors in memory before replacing that directory's snapshot in a single transaction. Each 768-element vector takes 3 KiB before row metadata. Embedding and database failures preserve any previous snapshot. The index identifies the snapshot by the canonical directory path and refuses replacement across different backend, device, model fingerprint, or vector dimensions. Use a separate index when changing models or devices. Put the database outside the checkout with `--db`, or exclude `.cidx-rust.db` and its `.cidx-rust.db-*` sidecars from Git.

## Index database

```sh
cargo run -- init
cargo run -- init --db /path/to/cidx-rust.db
cargo run -- init --postgres
```

`init` creates or upgrades the versioned Rust index and checks that its snapshot tables and columns are available. `index` applies the same migrations when it writes. SQLite defaults to `.cidx-rust.db` and rejects databases owned by another application. PostgreSQL reads `CIDX_DATABASE_URL`, requires a Unix-domain socket, and uses a dedicated `cidx_rust` schema. Install pgvector on the server and enable the `vector` extension in the `public` schema, or run initialization with a role that can create it.

## Semantic search

```sh
cargo run --locked --features mlx -- search 'parse commit history' --path .
cargo run --locked --features mlx -- mcp --path .
```

Use the same directory, database, and model as `index`. Both commands accept `--db <path>`, `--postgres`, and `--model-dir <path>`. The `inference` feature enables the same commands with Candle. Search queries must fit the model's token budget.

The CLI and the MCP stdio `search` tool use the same ranker. The tool accepts `query` and an optional `limit`. Results include the repository-relative file path, the strongest chunk's title and line range, and the cosine similarity score. The default is 10 files and the maximum is 50. The response reports whether the limit omitted more ranked files. Search reads the existing snapshot and refuses an embedding model that differs from the one that wrote it. The MCP server fixes the repository and SQLite path or PostgreSQL connection settings at startup. Restart it if the checkout moves or is replaced.

PostgreSQL search reconnects to the configured Unix-socket endpoint for each request. If the endpoint is redirected, each connection still has to match the repository and model. Search sets a five-second connection and lock timeout and a 30-second server statement timeout.

## Retrieval evaluation

```sh
cargo run --locked --features mlx -- eval --dataset eval/codeindex-0732641.json --path /path/to/corpus --db /path/to/cidx-rust.db
cargo run --locked -- eval --dataset eval/codeindex-0732641.json --results ranked.json
```

`eval` scores deduplicated ranked file paths against a labeled dataset and prints hit and recall at each `--k` cutoff, MRR at 10, index coverage of the labeled files and, in live mode, of the checkout's eligible files, and cold and warm latency as JSON, overall and per query kind. Live mode searches through the same operation as `search`. `--results` scores ranked paths that any tool wrote. Partial or unknown coverage, or a live index missing eligible checkout files, exits non-zero after the report unless `--allow-partial` is passed. See [eval/README.md](eval/README.md) for the dataset, the results format, and the benchmark procedure.

## Development

The minimum Rust version is 1.91.

Fresh source builds, including CI, require SSH read access to the pinned gemlet repository on `git.fugl.dev`. The CLI contract tests use a synthetic tokenizer fixture and run without a model cache.

```sh
cargo fmt --all --check
cargo lint
cargo test --workspace --locked
```

`cargo lint` runs Clippy on all workspace targets with the lockfile enforced and warnings denied. Rustfmt uses the 2024 style edition.
