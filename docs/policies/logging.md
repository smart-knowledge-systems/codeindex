# Logging

## One structured event per operation

Route operational logs through one shared emitter and canonical serialization path. Emit a terminal event at the operation boundary with a closed set of outcomes that covers success and failure. Gather relevant context while the operation runs. Use counters or metrics for high-frequency activity such as per-chunk processing. Reserve output streams according to the transport contract. CLI command data goes to stdout and diagnostics go to stderr. MCP messages own stdout in stdio mode.

## Names and correlation

Define event names centrally as `domain.action`, with dot-separated sub-actions where useful. Use service names that identify the emitting component and attach an opaque operation or request ID. Carry that ID through nested work where possible. Keep the event envelope small and put operation-specific counts, limits, and outcome details in `data`. Use numeric milliseconds for duration fields such as `duration_ms`.

## Sensitive data and errors

Keep source, queries, prompts, model output, credentials, and personal data out of logs. Repository paths, request URLs, headers, and third-party errors can contain sensitive values. Select and sanitize fields explicitly. When content correlation is needed, use a shared SHA-256 helper for a truncated `text_hash` and a numeric UTF-8 byte count in `text_length`, and account for the risk of guessing low-entropy values. Keep structured errors to bounded `error.type`, `error.message`, and `error.code` fields. Derive these from allow-listed values. Put contextual details such as whether an operation can be retried in `data`.

Use the same name, field limits, and serialization rules at emission and ingestion when a log sink is added. Preserve the canonical envelope across local and remote logging.
