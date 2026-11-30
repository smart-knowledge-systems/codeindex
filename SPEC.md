# Rust cidx design

cidx helps people and agents find where to look in a codebase. It ranks source, directories and commit history, and supports directory intent and drift. The CLI and MCP share the same search and graph operations so callers get the same rankings, limits and error behavior. cidx uses the graph for local navigation and ranking. Gortex remains a separate tool for deeper impact analysis and cross-repo contracts.

## Indexing

Use native Tree-sitter grammars. Extract named function and type declarations with repository-relative paths, UTF-8 byte ranges, and line numbers. Keep scope and symbol information for keyword queries and resolving graph edges. Start with Rust, then add grammars and fixtures per language. The `chunks` command emits token-bounded windows for one explicit Rust file. It shares the full-model document tokenizer with gemlet inference and reports the digest of the loaded tokenizer JSON. The local `scan` command walks Rust candidates, applies soft build defaults, nested `.gitignore` files and the selected root’s `.indexignore`, and scans each bounded UTF-8 buffer for credentials. Its output contains paths, sizes and decision reasons. The index preview uses that same checked buffer for chunking, so it does not reopen a file after scanning it.

Split long declarations at AST boundaries such as statements, match arms, and field groups. Use the declaration signature as the document title for continuation windows when it fits the budget. Keep the source range contiguous and account for context in the measured prompt. Use the configured document tokenizer, including its prompt and special tokens, to measure each input. If a single AST leaf exceeds the limit, split at valid UTF-8 boundaries and measure again. Keep each chunk linked to its enclosing symbol and source span for citations and aggregation.

The current index command writes one complete snapshot per canonical scan root, replacing its previous vectors atomically. Git ingestion redacts detected credentials in commit subjects before passing them to the CLI or the document embedder. Incremental updates will replace a changed file's chunks and edges together and remove them for deleted or newly excluded files. Coverage will record the revision and rules used for status and health checks. Directory summaries and commit history remain separate retrieval signals linked to indexed files.

## Retrieval

The first semantic search pass embeds requests with gemlet's query prompt. SQLite scores stored vectors with statically linked sqlite-vec and PostgreSQL uses pgvector cosine distance. Each backend selects the best chunk per file and returns its citation with the score. The CLI and MCP stdio tool share the same query operation, model check, result limit, and JSON fields. The read runs against a single repository snapshot.

Retrieve semantic and BM25 candidates at chunk level and fuse their rankings. Raise BM25 weight continuously with identifier density so a mixed query can use both channels. Use a small explicit equivalence table for natural-language expansion. Keep original terms and preserve a separate route for exact symbol matches.

Fold chunks into symbols, symbols into files, and files into directories. Use the strongest child as the initial aggregation rule so large symbols and files gain no advantage from extra chunks. Apply bounded summary and commit signals, and use the strongest chunk's source span as the first citation. Evaluate provenance-weighted HITS on import and call edges as an additional signal. Limit the influence of hubs so ubiquitous utility code cannot overwhelm query relevance. Expose ranking components for debugging and ablation.

Provide callers, dependents and depth-limited impact through both CLI and MCP. Track how each edge was resolved so callers can distinguish structural matches from name-only candidates. Enforce a response budget after ranking and report whether results or snippets were truncated.

## Embeddings and storage

The gemlet library embeds documents with the full EmbeddingGemma 2 model. Keep query and document embedding modes explicit across the provider interface. Evaluate QQI for query-only and full-index configurations on code before selecting either as a default. Index metadata records the backend and device, model fingerprint, and dimensions. On Apple Silicon, device identity includes the chip model. The MLX runtime revision is outside the stored identity. A different query model or backend can share an index only through an explicit pairing validated on code queries.

Distribute weights with a versioned manifest at `cdn.fugl.dev/models/<name>/<version>/manifest.json`. Verify file sizes and SHA-256 digests before activating a cached model. The verified marker records each file's size and modification time. Model loads hash only files whose recorded values differ and record the new time after a passing hash, and an explicit verify hashes everything. The load-time check therefore misses a same-size change that keeps the recorded modification time, such as bit rot or a restore that preserves times, so the explicit verify remains the integrity check after a restore or copy. TLS to the configured host and the manifest digests give integrity against that manifest, not authenticity of its publisher. A cached file can still change between verification and gemlet's load, so the cache relies on its directory permissions for that window. Resolve redistribution terms, MLX runtime distribution and the Linux provider before shipping model integration. The Rust binary and the model cache have independent release lifecycles.

Store vectors as little-endian floats in bundled SQLite and as native pgvector values in PostgreSQL. Use statically linked sqlite-vec for local vector retrieval. Storage changes come with paired migrations and backend checks. The initializer identifies SQLite indexes with an application ID and uses a separate PostgreSQL schema for Rust data. Keep the Rust index format separate from existing cidx indexes until a compatibility decision is made.

## Verification and rollout

Repair file-level eval labels against the corresponding source revision. Run both tools on the same repositories and score deduplicated ranked paths with recall at k and MRR. Record hit at k separately, along with warm and cold latency. Report identifier and natural-language queries separately and ablate the adaptive keyword weight, graph signal and vocabulary expansion. Use gemlet for the rematch to keep indexing independent of paid embedding APIs.

Once local retrieval and MCP are usable, define a versioned upload contract for cidx-cloud with shared fixtures for source hashes, chunk spans and edges. The cloud embed runner uses the same validated model space as the local client. Decide where query embeddings run before replacing the cloud's forked client implementation.
