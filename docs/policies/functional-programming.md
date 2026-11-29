# Functional programming

## Pure core, effects at the edges

Keep ranking, parsing decisions, validation, and data transformations deterministic from their explicit inputs. Pass in configuration and any time or randomness the calculation needs. Keep filesystem, Git, database, embedding, clock, and logging effects at the operation boundary. Use the same core functions from CLI and MCP handlers.

## Ownership and composition

Prefer immutable bindings and borrowed inputs. When transforming data, return the new value or take ownership of the value being changed. Local mutation of a buffer, parser cursor, or collection is appropriate when it keeps implementation or allocation costs down and callers cannot observe the intermediate state. Avoid shared mutable state and mutation of caller-owned values as hidden outputs.

Compose small functions with clear inputs and outputs. Use standard iterators and adapters for transformations where they make the pipeline easier to read. Closures can bind fixed configuration or pass behavior into a reusable operation. Choose a loop when it expresses stateful traversal, short-circuiting, or resource use clearly. Use recursion only when depth is bounded or otherwise safe. Favor direct code over introducing abstractions solely to resemble a functional pattern.

## Types and failures

Settle the data model before the code that moves it. Use structs for products, enums for distinct states, and exhaustive matches when every case has meaning. Model absence with `Option` and expected failure with `Result`. Handle failures where there is enough context to act on them and use `?` to propagate them otherwise. Reserve panics for violated internal invariants. Use typed errors when a caller needs to distinguish outcomes. Prefer standard Rust types and combinators to custom equivalents.
