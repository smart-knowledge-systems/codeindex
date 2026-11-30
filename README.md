# cidx

Rust rewrite of codeindex, a semantic search engine for codebases. See [SPEC.md](SPEC.md) for the retrieval and storage design.

```sh
cargo run -- chunks src/main.rs
```

`chunks` accepts one supported UTF-8 source or documentation file and prints JSON. Gemlet measures each window with the EmbeddingGemma 2 document prompt. The default limit is 2048 tokens, including the prompt and special tokens. Use `--max-tokens` to set a smaller budget. Every language supported by the original cidx parser uses native Tree-sitter declaration boundaries. Markdown and MDX use section headings. Content outside a recognized declaration or section, including imports and comments, remains searchable as filename-titled `text` chunks. Text chunks prefer line boundaries. Long inputs can split at UTF-8 boundaries.

The first window of a declaration or section uses its name as `document_title` when it fits the title budget. Oversized titles fall back to the filename or an empty title. Text windows keep the filename title unless it leaves no room for source text, and then use an empty title. Continuation windows can use the declaration's signature when the budget leaves enough room. Markdown section titles include their ancestor headings when the full path fits. Each window reports its exact `tokens` count. The report's `tokenizer_sha256` identifies the exact tokenizer JSON, including when Gemlet discovers it from a local model cache.

Byte ranges are zero-based with exclusive ends. Line ranges are one-based and inclusive. `declaration_start_byte` groups windows from the same declaration or section and is omitted for text chunks. Nested code declarations can overlap. For example, a Rust `impl` block or `mod` item is one declaration and each function, `const`, or `static` inside it is another. Markdown sections stop before their first child section and report a `heading_level` from 1 to 6. The report's `has_syntax_errors` and each structured window's `declaration_has_syntax_errors` identify parser recovery. A budget too small for a source character and its document prompt fails the command.

Gemlet finds the tokenizer in the local Ollama or Hugging Face model cache. Use `--model-dir <path>` to choose a store or snapshot, or `--tokenizer <path>` to supply only the tokenizer JSON. The command does not load inference weights or require MLX.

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
```

The `inference` feature without `mlx` selects gemlet's Candle backend. Run `index` from a Git repository or point it at a directory inside one. SQLite defaults to `.cidx-rust.db` under the selected directory. The command writes 768-dimensional embeddings for eligible file chunks and up to 20 recent redacted commit subjects. Empty subjects and subjects exceeding the model's token limit are skipped. The JSON report includes the counts, backend, model fingerprint, and vector dimensions. Eligible files without a grammar are embedded in full up to the 512 KiB file limit, which can cost more than the legacy indexer’s default first 50 lines.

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

## Development

The minimum Rust version is 1.91.

Fresh source builds, including CI, require SSH read access to the pinned gemlet repository on `git.fugl.dev`. The CLI contract tests use a synthetic tokenizer fixture and run without a model cache.

```sh
cargo fmt --all --check
cargo lint
cargo test --workspace --locked
```

`cargo lint` runs Clippy on all workspace targets with the lockfile enforced and warnings denied. Rustfmt uses the 2024 style edition.
