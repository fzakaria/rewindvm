# Rewind VM Agent Conventions

## CLI-to-SDK Parity

Every programmatic capability exposed through the CLI (`crates/rewind/src/cmd/cluster.rs` and `--node` cluster commands) must also be exposed through the cluster gRPC server (`proto/rewind/cluster/v1/cluster.proto`, `crates/rewind-core/src/cluster_grpc.rs`) and the Python SDK (`sdk/python/rewind/`).

- **Zero gaps from CLI to SDK**: when adding or changing a CLI command, subcommand, or flag that makes sense programmatically, wire the matching gRPC method/field and Python SDK method (`Cluster` and `NodeHandle`, where node-scoped) in the same change, and regenerate `sdk/python/rewind/_proto/`.
- **SDK-only features are fine**: interactive/reactive orchestration primitives (signals, barriers, live snapshots, fan-out, live screenshots, zero-port gRPC `Tunnel` inspection streams) may live in the gRPC server and SDK without a CLI equivalent.
- **CLI-only exceptions**: interactive TTY/GUI/host-setup/packager commands (`shell`, `gdb`, `open`, `doctor`, `pmu`, `generate`, `bugreport`, `build`) stay CLI-only.

## File-Path Bulk I/O

Transfer binary artifacts (screenshots, videos, `.pcap` captures, snapshots, large guest file exports) by accepting host file paths and writing directly to disk in `rewind cluster serve`, returning only compact structured metadata over gRPC. Keep gRPC unary payloads small and structured instead of piping bulk blobs.

## Python SDK Architecture

- Keep `sdk/python/rewind/` **async-only** (`asyncio` + pure-Python `grpclib`/`protobuf`; keep `rewind.guest` inside cluster VMs pure Python stdlib with zero third-party dependencies).
- Keep the package modular by concern (`cluster.py`, `node.py`, `grpc_client.py`, `hid.py`, `types.py`, `guest.py`, `_proto/`): host callers import `from rewind import Cluster`; guest code inside cluster VMs imports `from rewind.guest import meta, signal, barrier`.
- Before finishing any CLI or SDK change, verify Rust clippy (`cargo clippy --workspace --lib --bins --tests -- -D warnings`) and exercise the affected SDK methods end-to-end against `rewind cluster serve`.

## No Embedded Source Code

- **NEVER** embed multi-line source code (Python, shell, JS, SQL, HTML, etc.) as string literals or heredocs inside another source file (e.g., no `GUEST_SCRIPT = r"""..."""` in Python or `python3 - <<'PY'` in shell scripts).
- Put guest scripts and helper programs in standalone files with proper extensions and read them from disk (`Path(...).read_text()` / `files={...}`).
