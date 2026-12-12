# Vision archive recovery and media watchdog

The receiver acknowledges a complete frame only after `sync_data` succeeds.
On Unix the archive directory is also synced before the first acknowledgement.
An exclusive OS file lock covers validation, tail repair, append, and ACK, so
cooperating receiver processes cannot interleave frame writes or independently
overshoot the same archive size limit. Lock contention fails the session.

On reopening, complete frames are structurally validated. An incomplete final
header or payload is truncated to the previous complete boundary and synced.
Complete corruption is retained, reported, and never silently discarded. Legacy
channel-1 control frames are retained if their envelopes validate. New ingress
forwards channel-0 RTP only; RTCP cannot renew readiness. The archive is an
append-only transport fixture, not a searchable NVR or deduplicating database.

Limits: archive recovery scans up to the configured archive cap once before the server starts listening; per-frame disk synchronization trades throughput for durable ACKs.
A disconnected client may replay a durably written but unacknowledged frame.
Storage-device guarantees and physical camera behavior remain unverified.

## Verification

Run `cargo test --manifest-path vision-node/Cargo.toml --all-targets` and
`cargo clippy --manifest-path vision-node/Cargo.toml --all-targets -- -D warnings`.
Synthetic loopback and temporary-file regressions cover malformed CSRC/extension/
padding, control-only streams, trickling frames, all incomplete final-frame byte
boundaries, complete-corruption preservation, competing writers, archive cap,
and ACK timeout followed by recovery. The interrupted-tail regression fails on
the previous implementation, which appended after the truncated frame and
permanently desynchronized the archive.

RTP structure reference: https://www.rfc-editor.org/rfc/rfc3550.html (sections
5.1 and 5.3.1). RTCP validation here checks envelopes only, not every report's
semantic content or compound-session conformance.
