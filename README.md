# Project Apex-Kinetic

Project Apex-Kinetic is a hardened edge node framework that decouples legacy robotic controller primitives into a memory-safe, zero-trust architecture.

![Hardware Showcase](./docs/assets/dcdb85d9-d2ce-464a-8ad8-ef19d00002c7.jpeg)

Clean-room implementation for:

- `data-plane/`: Rust-based low-level runtime and hardware abstraction layer (HAL)
- `vision-node/`: Rust-based secure RTSP/mTLS ingress worker for edge video capture
- `control-plane/`: Python asyncio telemetry orchestration and Kafka ingestion
- `infra/opentofu/app-k8s/`: Kubernetes workload and network-policy deployment source
- `config/`: Kafka topic definitions and hardware expansion configuration

## Data-Plane Driver Components

Rust driver models translated from the legacy robot source with translated and memory safe components:

- `drv8835`: DRV8835 motor controller pin map and direction/PWM command model
- `tb6612`: TB6612 dual H-bridge controller with standby handling
- `mpu6050`: MPU6050 IMU calibration constants and yaw integration helper
- `rgb_led`: single-pixel RGB LED state model
- `key`: debounced key input state model
- `line_tracking`: ITR20001 left, middle, and right line tracking readings
- `voltage`: battery voltage conversion and compensation formula
- `ultrasonic`: trigger/echo distance conversion for the ultrasonic sensor
- `servo`: two-axis servo command model with angle limits
- `ir_receiver`: NEC infrared command decode table

See `docs/drivers.md` for the driver inventory and migration notes.
The modeled data-plane runtime now defaults to zero motor output. A command
watchdog requires a current controller generation, fresh command, controller
connection, sufficient voltage, and safe proximity before it permits motion.
The simulated proximity loop no longer deadlocks while stopping motors, and
the main loop cannot immediately override a stop with an unconditional drive
command. No physical GPIO/PWM board adapter has been validated.

The vision node publishes a versioned `system.health` event to Kafka during
startup, certificate loading, mTLS connection, stream operation, and failures.
Events have monotonic per-instance sequences and dependency-level status while
avoiding certificate paths, credentials, or raw stream data. Set
`KAFKA_BOOTSTRAP_SERVERS` to the broker address; publication failures are logged
so video ingress can still run when telemetry is temporarily unavailable.
The vision deployment uses the binary's `--health-check` command as its
readiness probe; it requires a recent `ready` snapshot from the mTLS stream.
The liveness probe remains process based.
The vision worker now opens an RTSP 1.0 session over TCP, negotiates one
interleaved RTP track, validates RTP framing, and forwards packets over its
mTLS connection. `ready` requires a packet to reach the downstream socket;
source setup, stale media, and forwarding failures make the worker unhealthy.
The reader caps RTSP headers, SDP, and media packets, and the forwarding write
has a two-second backpressure deadline. It reconnects to a lost camera with
bounded delays. Camera URLs containing userinfo credentials are rejected so
they cannot enter logs. Digest/Basic RTSP authentication, RTP decoding, and
NVR-specific playback protocols are not implemented. SDP aggregate/media controls
and relative Content-Base/Content-Location references are resolved separately;
video is selected when advertised. Framing and session headers cannot be
ambiguous, and controls must stay on the configured camera origin. The downstream mTLS peer
must understand the interleaved RTP packet framing. The local fixture tests
exercise a synthetic RTSP server and downstream packet sink; no physical
camera or NVR has been validated.

An opt-in mTLS packet receiver is available with `vision-node --receiver`.
Set `VISION_RECEIVER_BIND`, `MTLS_SERVER_CERT_PATH`, `MTLS_SERVER_KEY_PATH`,
`MTLS_CLIENT_CA_PATH`, and `VISION_RECEIVER_OUTPUT` before starting it. It
requires a client certificate signed by the configured CA, validates each
interleaved RTP frame, bounds packet size and idle time, and archives the
framed stream. It acknowledges each accepted packet, and the worker requires
that acknowledgment before marking downstream media flow healthy. Set the
vision worker's `NVR_TARGET_HOST` and `NVR_TARGET_PORT`
to this receiver, with the matching CA and client certificate. The archive is
a real downstream transport fixture. `VISION_RECEIVER_MAX_BYTES` caps the
archive (1 GiB by default); a full archive rejects new packets. It is not an
RTSP playback server or an
NVR decoder. Camera and NVR hardware validation remains outstanding.
On Unix, the archive must be owner-only because it contains raw media.

The receiver now holds an exclusive OS archive lock, checks the existing file
against the configured size limit, and repairs only an incomplete final frame
before appending. Complete malformed frames are preserved and rejected for
inspection. Each ACK follows a file data sync (and directory sync on Unix);
a blocked ACK expires after two seconds and releases the session. An ACK lost
after persistence may cause a duplicate frame on replay; this is not exactly-once
storage. Recovery scans the bounded archive once before the receiver starts listening, so large
archives add startup work. File locking requires Rust 1.89 or newer.

Ingress validates RTP CSRC, extension, and padding bounds using RFC 3550's
structure, skips structurally valid interleaved RTCP control packets, and only
counts actual RTP as media flow. Control-only traffic is bounded, a complete
media frame must arrive within five seconds, and setup has a total fifteen-second
deadline. These checks do not decode media or prove camera identity beyond the
configured transport. See `docs/vision-recovery.md` for replay and failure tests.


## CI/CD and Infrastructure Tests

The repository now includes a GitHub Actions pipeline in `.github/workflows/ci.yml` with three gates:

- Rust formatting, Clippy, and tests for `data-plane/` and `vision-node/`
- Python repository contract tests for Kubernetes manifests, Kafka topics, and workflow coverage
- Container image builds for `control-plane/`, `data-plane/`, and `vision-node/`
- OpenTofu formatting, validation, and `tofu test` for the Kubernetes workload module in `infra/opentofu/app-k8s/`

Run the local checks with:

```bash
cargo test --manifest-path data-plane/Cargo.toml --all-targets
cargo test --manifest-path vision-node/Cargo.toml --all-targets
python -m pip install -r tests/requirements.txt
python -m unittest discover -s tests -p 'test_*.py'
```

Build the service images locally with:

```bash
docker build -t apex-kinetic/control-plane:local ./control-plane
docker build -t apex-kinetic/data-plane:local ./data-plane
docker build -t apex-kinetic/vision-node:local ./vision-node
```

Kubernetes workload, namespace, and network-policy resources are defined only in `infra/opentofu/app-k8s/`. Static Kubernetes YAML is intentionally not checked in so OpenTofu remains the single deployment source.

Deploy the stack to a local `kind` cluster with:

```bash
make local-up
```

See `docs/local-deployment.md` for prerequisites, overrides, status checks, and teardown.

## Deployment Roadmap

The next deployment work should turn the current modeled runtime into an end-to-end deployable edge stack:

1. Done: Containerize all services with production Dockerfiles and CI image-build coverage.
2. Done: Replace raw Kubernetes Pods with controller-managed Deployments or DaemonSets, including probes and resource requests.
3. Done: Remove configuration drift by making OpenTofu the only Kubernetes deployment source.
4. Done: Add a documented local deployment target using `kind` with a Kafka-compatible broker.
5. Next: Publish immutable images to GHCR from CI using commit SHA tags.
6. In progress: the Rust vision node now publishes its runtime health to
   `system.health`; other services still need the same runtime contract.

---

![Endpoint Application Showcase](./docs/assets/1dfe2298-0b7f-4b47-8931-e2a6a51b0a1a.jpg)

### Safe safety-controller replay

`cargo run --manifest-path data-plane/Cargo.toml --example safety_replay`
emits versioned synthetic NDJSON from the actual pure safety model, with assertions
for command reordering, obstacle interlock, watchdog expiry, and generation fencing.
It constructs no drivers and performs no actuation. Within a generation, command
observation times must follow a shared monotonic clock: older commands and changed
commands at an already used timestamp are rejected; identical retries are allowed.
This model does not establish hardware safety certification or authenticate senders.
