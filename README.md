# cidx

Rust rewrite of codeindex, a semantic search engine for codebases. The first command reports the declaration spans that will feed the index. See [SPEC.md](SPEC.md) for the retrieval and storage design.

```sh
cargo run -- chunks src/main.rs
```

`chunks` accepts one UTF-8 Rust source file and prints JSON. It reports named functions, including methods and trait signatures, and named structs, enums, traits, unions and type aliases. Byte ranges are zero-based with exclusive ends. Line ranges are one-based and inclusive. A trait range and its methods can overlap. `has_syntax_errors` identifies partial results from parser recovery.

## Development

```sh
cargo fmt --all --check
cargo lint
cargo test --workspace --locked
```

`cargo lint` runs Clippy on all workspace targets with the lockfile enforced and warnings denied. Rustfmt uses the 2024 style edition.
