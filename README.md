# cidx

Rust rewrite of codeindex, a semantic search engine for codebases. The first command splits Rust declarations into model-sized chunks for indexing. See [SPEC.md](SPEC.md) for the retrieval and storage design.

```sh
cargo run -- chunks src/main.rs
```

`chunks` accepts one UTF-8 Rust source file and prints JSON. It uses the EmbeddingGemma 2 document prompt with the declaration name as the title, then measures each chunk with gemlet's tokenizer. The default limit is 2048 tokens, including the prompt and special tokens. Use `--max-tokens` to set a smaller budget. Chunking prefers AST boundaries and can split an oversized leaf at UTF-8 boundaries. It reports named functions, including methods and trait signatures, and named structs, enums, traits, unions and type aliases. Byte ranges are zero-based with exclusive ends. Line ranges are one-based and inclusive. `declaration_start_byte` groups windows from the same declaration. Each window reports its exact `tokens` count. A trait range and its methods can overlap. `has_syntax_errors` identifies partial results from parser recovery.

Gemlet finds the tokenizer in the local Ollama or Hugging Face model cache. Use `--model-dir <path>` to choose a store or snapshot, or `--tokenizer <path>` to supply only the tokenizer JSON. The command does not load inference weights or require MLX.

## Development

Cargo fetches gemlet from `git.fugl.dev` using your SSH Git access.

```sh
cargo fmt --all --check
cargo lint
cargo test --workspace --locked
```

`cargo lint` runs Clippy on all workspace targets with the lockfile enforced and warnings denied. Rustfmt uses the 2024 style edition.
