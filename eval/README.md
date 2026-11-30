# Retrieval evaluation

`codeindex-0732641.json` labels file-level retrieval on the TypeScript codeindex at revision `0732641983aad6ee98d2b364e823ac2a86e4a6df` of `smart-knowledge-systems/codeindex`. `cidx eval` scores any tool's ranked file paths against it, so cidx and Gortex are measured on the same corpus with the same metrics.

## Dataset

Each query has an `id`, the `query` text, a `kind`, the `expected_files` that answer it, and a short `rationale`. `ident` queries name a symbol. `nl` queries describe behavior in prose. Paths are relative to the corpus root and must exist at the pinned revision. After editing labels, check them against a clone of the corpus (see [Check out the corpus](#check-out-the-corpus)) with the ignored unit test, which fails if the clone lacks the revision or any labeled path:

```sh
CIDX_EVAL_CORPUS="$SCRATCH/corpus" cargo test --locked --bin cidx shipped_labels_exist_in_the_corpus_clone -- --ignored
```

The queries come from the TypeScript eval sets `eval/dataset.json` and `eval/cross-repo-dataset.json` on `main`. Their labels were repaired against the pinned revision, where several labeled files had been deleted or split. The identifier queries are new and target central functions. Each `ident` query labels only the file that defines the symbol, not its callers. The source queries `ruby-class-inheritance`, `ruby-module-mixin` and `ruby-attr-accessor` were narrowed to what `test/fixtures/sample.rb` contains, because no class there includes a module and it declares `attr_reader` only. These source queries were dropped:

- `negative-kubernetes` has no relevant file, so hit and recall are undefined for it.
- `ambiguous-types` asks for "types and interfaces" without naming any. Dozens of corpus files export interfaces or type aliases, so labeling a few dedicated type modules penalizes tools that return the others, and labeling every one rewards any TypeScript file.
- `kotlin-sealed-class`, `kotlin-extension-function` and `kotlin-coroutine-suspend` describe constructs that `test/fixtures/sample.kt` does not contain.
- `swift-enum-associated-values`, `swift-async-await` and `swift-property-wrapper` describe constructs that `test/fixtures/sample.swift` does not contain. Its only enum has plain cases.
- `ruby-block-yield` and `ruby-proc-lambda` describe constructs that `test/fixtures/sample.rb` does not contain.
- `lua-closure-upvalue` and `lua-coroutine-resume` describe closures and coroutines that `test/fixtures/sample.lua` does not use.

## Metrics

`cidx eval` deduplicates each ranked path list, keeping first occurrences, then reports per query kind and overall:

- `hit` at each k: the share of queries with any labeled file in the top k.
- `recall` at each k: the mean share of each query's labeled files found in the top k.
- `mrr_at_10`: the mean reciprocal rank of the first labeled file, counting zero beyond rank 10.
- `coverage`: whether every labeled file is in the index. A `partial` status lists the missing files and the command prints `PARTIAL INDEX` to stderr. An `unknown` status means the results carried no file inventory or the slice has no queries. Either status still prints the report but makes the command exit non-zero unless `--allow-partial` is passed. Treat scores from either as incomplete.
- `index`, reported once for the run: `indexed_files` counts the files in the index or results inventory. In live mode, `eligible_files` counts the checkout files that the indexer's walker admits and that contain more than whitespace, and `unindexed_eligible_files` lists those the index lacks. A non-empty list means the index covers only part of the checkout, such as an index built from the labeled files alone, so the command prints `PARTIAL INDEX` and exits non-zero unless `--allow-partial` is passed. A results file has no checkout, so `eligible_files` is null there and only labeled coverage is checked.
- `latency`: `cold_ms` is the run's first query. A kind's slice reports it only when the run's first query is of that kind, and it is null when that query has no `latency_ms`. `warm_median_ms` and `warm_p95_ms` cover the slice's other queries. The p95 uses the nearest rank. In live mode the cold time includes resolving the index and loading the model.

`--k` takes comma-separated cutoffs and defaults to `1,5,10`. Live search returns at most 50 results and the eval drops commit results from them, so live cutoffs must be 50 or less and a run can rank fewer than 50 files. Live mode reads the index inventory from the same snapshot checks as search, so a snapshot written before keyword search fails with the reindex error until `cidx index` rewrites it.

## Check out the corpus

Clone the corpus into a scratch directory, outside any checkout you work in:

```sh
SCRATCH="$(mktemp -d)"
git clone --no-checkout https://github.com/smart-knowledge-systems/codeindex.git "$SCRATCH/corpus"
git -C "$SCRATCH/corpus" checkout --detach 0732641983aad6ee98d2b364e823ac2a86e4a6df
```

## Run cidx

Index the corpus into a scratch database, then evaluate it with the same database and model:

```sh
cargo run --locked --release --features mlx -- index "$SCRATCH/corpus" --db "$SCRATCH/cidx.db"
cargo run --locked --release --features mlx -- eval \
  --dataset eval/codeindex-0732641.json \
  --path "$SCRATCH/corpus" --db "$SCRATCH/cidx.db" \
  > "$SCRATCH/cidx-report.json"
```

Live mode accepts `--postgres` and `--model-dir` like `search`, and ranks files with the same search operation as `cidx search` and the MCP `search` tool. It reads the indexed file list from the snapshot to compute coverage.

Live mode refuses to run unless the checkout containing `--path` is at the dataset revision. The dataset gives that revision as a full commit ID, so a branch or tag cannot shadow it. The report records the checkout's full commit as `checkout_revision`, which is null when scoring a results file. It also refuses a checkout with staged, unstaged or untracked changes, so keep the database outside the corpus. The index does not yet record the revision it was built from, so eval cannot check that the index matches the checkout. Index from the same clean checkout you evaluate.

The corpus is mostly TypeScript and Markdown, with Kotlin, Lua, PHP, Ruby, Scala and Swift fixtures. The indexer's walker admits every labeled file, so `cidx scan "$SCRATCH/corpus"` lists all of them. It skips `test/secrets.test.ts` for credential-like content, which no query labels.

## Score another tool

`--results <path>` scores a ranked-results file without loading a model or opening a database:

```json
{
  "corpus": {
    "repo": "https://github.com/smart-knowledge-systems/codeindex.git",
    "revision": "0732641983aad6ee98d2b364e823ac2a86e4a6df"
  },
  "indexed_files": ["src/cli.ts", "src/config.ts"],
  "queries": [
    {"id": "config-loading", "ranked_paths": ["src/config.ts", "src/cli.ts"], "latency_ms": 41.5}
  ]
}
```

`corpus` must match the dataset. `queries` needs exactly one entry per dataset query, in the order they ran, so the first entry is the cold query. `ranked_paths` are corpus-relative and best first. Duplicates are allowed and scored once. `latency_ms` is optional. `indexed_files` is optional, but without it coverage is `unknown`. When it is present, every ranked path must appear in it.

```sh
cargo run --locked -- eval --dataset eval/codeindex-0732641.json --results "$SCRATCH/gortex-results.json"
```

## Produce Gortex results

These steps have not been run. Set `GORTEX_SRC` to a Gortex checkout. Its `gortex eval recall` command scores symbol IDs against its own fixture format and reports only aggregates, so drive its search tool once per query instead and record the file of each result in rank order.

Build Gortex, then track and index only the scratch corpus:

```sh
(cd "$GORTEX_SRC" && go build -o "$SCRATCH/gortex" ./cmd/gortex)
"$SCRATCH/gortex" daemon start
"$SCRATCH/gortex" track "$SCRATCH/corpus"
"$SCRATCH/gortex" status
```

Confirm the search operation and result schema before scripting, then call search for one query:

```sh
"$SCRATCH/gortex" call capabilities --arg domain=search --arg detail=schema
"$SCRATCH/gortex" call search --format json --arg operation=symbols --arg 'query=configuration loading'
```

For each dataset query, time the call, map each result to its corpus-relative file path in rank order, and append `{"id", "ranked_paths", "latency_ms"}` to the results file. Record the corpus file inventory Gortex indexed as `indexed_files`. Keep the dataset order so the first call is the cold query, and restart the daemon before the run if the cold time matters. Enable an embedder for semantic ranking when comparing against cidx's vector search, and record which one in the run notes. Stop the daemon with `"$SCRATCH/gortex" daemon stop` and remove the tracked repository with `"$SCRATCH/gortex" untrack "$SCRATCH/corpus"` when done.
