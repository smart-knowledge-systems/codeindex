# Testing philosophy

## Select tests by risk

Test observable behavior at the lowest layer that exposes the defect. Prioritize bugs that can corrupt durable data, invalidate retrieval results, leak sensitive data, or break a public contract. Test custom parsing, sanitization, transformation, byte accounting, schema migration, persistence, and recovery. When fixing behavior, first reproduce the failure on the old code and verify that the same regression test passes with the fix.

Trust Rust's compile-time guarantees, exhaustiveness checks, and documented library contracts. Test what cidx adds at boundaries such as deserialization, subprocesses, native code, and SQL. Avoid tests that restate a declarative schema, duplicate a lower-layer assertion, or enshrine implementation choices. Exercise producer and consumer compatibility using output from the real producer where practical. Prefer simplifying the implementation over adding tests that preserve incidental complexity. Coverage targets are no substitute for identifying risk.

## Isolate fixtures

Keep small unit tests beside the Rust implementation and command or protocol contract tests under `tests/`. Use synthetic fixtures and scratch repositories and databases, including for migrations, hooks, and Git operations. A test may read a shipped artifact when the artifact itself is under test. Never use the working repository's history, refs, local index, or shared database as fixture state. Storage changes require verification against both SQLite and PostgreSQL.

## Make execution deterministic

Inject a fixed clock where time matters and await completion through a result, channel, stream event, or persisted milestone. Use timeouts as failure bounds. Avoid sleeps, polling, elapsed-time assertions, and retries as synchronization. Specify locale or timezone for tests that depend on them and keep mutable test state isolated. Extend an existing case or table when it covers the same contract.
