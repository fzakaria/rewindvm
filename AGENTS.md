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

## Transactional State & Single Authority

- **Stage-then-commit**: For every fallible stateful operation (disk writes, flush, snapshot restore/save, multi-node cluster restore, worker handoff), finish all fallible I/O, validation, and remote probes into a staged value before mutating live state, then commit via an infallible swap or atomic rename.
- **One authority per schema and dependency graph**: Share a single decoder/enumerator between restore paths and `rewind gc` (see `extract_cluster_manifest_images` and `collect_keyframe_live_assets` in `crates/rewind-core/src/cluster.rs`), and keep `gc` fail-closed on unreadable, truncated, or malformed artifacts. Reuse an existing persistence format before introducing a second one.
- **Seal external inputs at open time**: Isolate mutable host files (such as read-only base disk images) into a private CoW clone or content-addressed copy when opened rather than relying on the external path staying unchanged.
- **Thin platform seams**: Keep cluster orchestration, restore phases, and validation in platform-neutral code; confine `#[cfg(target_os = ...)]` branches to the lowest transport or hypervisor seam.
- **Simplify before layering**: Whenever a bug fix would add a new file format, marker file, or IPC message, first check whether unifying or deleting an existing layer removes the bug class.

## Verification Before Review or Merge

- **Both platforms**: Run `cargo clippy --locked --workspace --lib --bins --tests --examples -- -D warnings` and the affected unit tests on both macOS and Linux (via Hotbed when working on macOS).
- **Prose check**: Run `python3 tools/check-prose.py` on all modified files (enforced on docs, scripts, and Rust comments).
- **Adversarial tests**: Cover every new stateful path with fault-injection or invariant tests (failed/short I/O, 1-byte corruption, `0o000` permissions, sibling failures) alongside happy-path tests.
