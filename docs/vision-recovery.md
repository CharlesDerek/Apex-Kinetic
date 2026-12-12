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

## RTSP session negotiation

SDP session control and media control have different purposes. The client now
selects the first video track when present (otherwise the first media track),
uses its resolved URI for SETUP, and uses session-level aggregate control for
PLAY when advertised. Without aggregate control it plays the selected track.
Relative controls resolve against Content-Base, then Content-Location, then the
DESCRIBE request URI. This fixes conventional `a=control:*` descriptions that
previously attempted SETUP on an aggregate `/*` path and ignored the camera's
advertised base. URI resolution uses the locked `url` crate.

Session headers are case insensitive and framing/session headers must occur
once. Content-Length must be a nonnegative decimal integer, and the negotiated
interleaved channels must be exactly 0-1, not a prefix such as 0-10. Control URIs
with credentials, whitespace, fragments, another scheme, or another host/port
are rejected: cross-origin media needs separate connections that this one-track
client does not implement. Relative URL resolution follows RFC 2326 Appendix C
(https://www.rfc-editor.org/rfc/rfc2326.html#appendix-C).

Four real loopback negotiation regressions inspect DESCRIBE/SETUP/PLAY requests
and exercise aggregate descriptions, media selection, base/location resolution,
case-insensitive session IDs, conflicting framing fields, channel mismatches,
and unsupported control origins. All four fail against the prior client and
pass with the corrected negotiation. Physical cameras remain unverified.

Camera source authorities now use the same URL parser as SDP controls. IPv6
literals connect without brackets at the socket layer while retaining brackets
in DESCRIBE, SETUP and PLAY request URIs. Source fragments are rejected before
opening a connection. A real IPv6 loopback handshake regression fails against
the former first-colon authority parser and passes with the corrected parser.
