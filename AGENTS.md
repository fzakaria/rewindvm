# Rewind VM Agent Conventions

## CLI-to-SDK Parity

Every programmatic capability exposed through the CLI (`crates/rewind/src/cmd/cluster.rs` and `--node` cluster commands) must also be exposed through the cluster gRPC server (`proto/rewind/cluster/v1/cluster.proto`, `crates/rewind-core/src/cluster_grpc.rs`) and the Python SDK (`sdk/python/rewind/`).

- **Zero gaps from CLI to SDK**: when adding or changing a CLI command, subcommand, or flag that makes sense programmatically, wire the matching gRPC method/field and Python SDK method (`Cluster` and `NodeHandle`, where node-scoped) in the same change, and regenerate `sdk/python/rewind/_proto/`.
- **SDK-only features are fine**: interactive/reactive orchestration primitives (signals, barriers, live snapshots, fan-out, live screenshots, zero-port gRPC `Tunnel` inspection streams) may live in the gRPC server and SDK without a CLI equivalent.
- **CLI-only exceptions**: interactive TTY/GUI/host-setup/packager commands (`shell`, `gdb`, `open`, `doctor`, `pmu`, `generate`, `bugreport`, `build`) stay CLI-only.

## File-Path Bulk I/O

Transfer binary artifacts (screenshots, videos, `.pcap` captures, snapshots, large guest file exports) by accepting host file paths and writing directly to disk in `rewind cluster serve`, returning only compact structured metadata over gRPC. Keep gRPC unary payloads small and structured instead of piping bulk blobs.

- **Centralized host path resolution**: Route every host path field in the Python SDK through `_host_path()` (`sdk/python/rewind/cluster.py`) and every relative path in `crates/rewind-core/src/cluster_grpc.rs` through the server's `resolve_path` workdir helper; never pass raw `os.fspath` or unnormalized `PathBuf` directly to `std::fs`.

## Python SDK Architecture

- Keep `sdk/python/rewind/` **async-only** (`asyncio` + pure-Python `grpclib`/`protobuf`; keep `rewind.guest` inside cluster VMs pure Python stdlib with zero third-party dependencies).
- Keep the package modular by concern (`cluster.py`, `node.py`, `grpc_client.py`, `hid.py`, `types.py`, `guest.py`, `_proto/`): host callers import `from rewind import Cluster`; guest code inside cluster VMs imports `from rewind.guest import meta, signal, barrier`.
- Keep in-guest locks fork-safe (`os.register_at_fork`) so multithreaded guests that call `fork()` never inherit a locked probe or region mutex.
- Before finishing any CLI or SDK change, verify Rust clippy (`cargo clippy --workspace --lib --bins --tests -- -D warnings`) and exercise the affected SDK methods end-to-end against `rewind cluster serve`.

## No Embedded Source Code

- **NEVER** embed multi-line source code (Python, shell, JS, SQL, HTML, etc.) as string literals or heredocs inside another source file (e.g., no `GUEST_SCRIPT = r"""..."""` in Python or `python3 - <<'PY'` in shell scripts).
- Put guest scripts and helper programs in standalone files with proper extensions and read them from disk (`Path(...).read_text()` / `files={...}`).

## Transactional State & Single Authority

- **Stage-then-commit**: For every fallible stateful operation (disk writes, flush, snapshot restore/save, multi-node cluster restore, checkpoint release, crash, worker handoff), finish all fallible I/O, validation, and remote probes into a staged value before mutating live state, then commit via an infallible swap or atomic rename.
- **Invalidation by `Option::take()`, not side-band flags**: Represent released checkpoints, dropped resources, and closed handles as `None` (dropping their full payload) rather than a `released: bool` flag that callers can forget to check or leak state behind.
- **Stamp canonical coordinates at creation**: Record immutable cluster virtual time and epoch/boot tags (such as `(boot_count, CheckpointId)` and `(hash, first_ns)`) when an event or handle is created instead of converting with mutable clock anchors later, discarding discovery times, or latching run-local observations onto worker-lifetime flags.
- **One authority per schema and dependency graph**: Share a single decoder/validator between restore paths and `rewind gc` (never duplicate `match version` blocks across restore and GC), and keep `gc` fail-closed on unreadable, truncated, trailing-byte, or malformed artifacts. Reuse an existing persistence format before introducing a second one, and do not retain unshipped mid-PR intermediate wire versions.
- **Compatibility triad for VM and recording changes**: Any change to guest memory layout or recording format must (1) include a discriminator in run/cluster ID hashing that preserves legacy IDs, (2) keep shipped legacy files decodable or explicitly rejected fail-closed, and (3) preserve replay behavior of legacy recordings.
- **Seal external inputs at open time**: Isolate mutable host files (such as read-only base disk images) into a private CoW clone or content-addressed copy when opened rather than relying on the external path staying unchanged.
- **Thin platform seams**: Keep cluster orchestration, slice-boundary hooks (such as stamping `HDR_NOW_NS`), restore phases, and validation in platform-neutral code; confine `#[cfg(target_os = ...)]` branches to the lowest transport or hypervisor seam so x86 KVM, arm64 KVM, and macOS HVF cannot drift.
- **Simplify before layering**: Whenever a bug fix would add a new file format, marker file, or IPC message, first check whether unifying or deleting an existing layer removes the bug class.

## Verification Before Review or Merge

- **Lint and prose (every change)**:
  - Run `cargo clippy --locked --workspace --lib --bins --tests --examples -- -D warnings` on macOS and Linux (`amd64` and `arm64` via `hotbed run --arch <arch>`).
  - When `crates/rewind-init` changes, also check its standalone workspace: `(cd crates/rewind-init && cargo clippy --locked --all-targets -- -D warnings)`.
  - Run `python3 tools/check-prose.py` on all modified and added files (enforced on docs, scripts, and Rust comments).
- **Linux KVM verification (x86_64 and ARM64, via `hotbed run --arch amd64` and `--arch arm64`)**:
  - Build guest images when kernel patches, guest C code, or `rewind-init` change: `nix build .#kernel -o /work/kernel && nix build .#initrd -o /work/initrd`.
  - Export `REWIND_INITRD=/work/initrd/initrd` and `REWIND_KERNEL=/work/kernel/vmlinux` on x86_64 or `/work/kernel/Image` on ARM64 (the kernel output filename differs by architecture).
  - Run affected unit tests plus the KVM integration suites:
    - `cargo test --locked -p rewind-core --test formats -- --nocapture` (x86_64 recorded format parity)
    - `cargo test --locked -p rewind-core --test standalone_virtio -- --nocapture` (standalone VirtIO v2, replay, `cat`/`files`/`shell`)
    - `cargo test --locked -p rewind-core --test cluster_parallel -- --nocapture` (cluster VirtIO v2, snapshots, fault injection, replay)
  - Stage reusable Hotbed artifacts under `/work/` (persists across `hotbed run` calls; `/tmp` does not). Commands detach after 2 minutes; follow up with `hotbed output <id> --wait --timeout 900`.
- **macOS Apple Silicon HVF and nested L2 verification (local only; not in CI)**:
  - Codesign any local `rewind` binary before booting HVF VMs: `codesign --entitlements crates/rewind/entitlements.plist --force -s - target/debug/rewind`.
  - Run `./tools/test-hvf-virtio.sh` to verify L1 HVF VirtIO v2 (blk/console/rng/net/fs, crash/restart, v10 snapshot reopen, replay), L1 standalone (`virtio-console`/`rng`, `cat`/`files`/`shell`), and L1 `nested_kvm=True` + L2 standalone (vGICv3) + L2 2-node cluster + L0 snapshot/restore + `replay(machine="every")`. When `target/hvf-test-artifacts/` is missing artifacts, the script builds `Image`, `initrd`, static musl `rewind-linux-aarch64`, and `busybox.erofs` via `hotbed run --arch arm64` automatically (override paths with `REWIND_KERNEL`, `REWIND_INITRD`, `REWIND_LINUX_BIN`, `REWIND_TEST_EROFS`).
- **Determinism regression tests**: Whenever we discover anything that breaks determinism (untrapped host counters, unmasked CPU RNG/PMU/WFxT features, IRQ/timer jitter, or snapshot/restore drift), add automated regression tests for both the exact leak and related determinism surfaces across affected platforms (verifying multi-run equivalence and `replay(machine="every")`).
- **Adversarial and boundary tests**: Cover every new stateful path with fault-injection and boundary-crossing tests alongside happy-path tests: post-error usability (verify the live handle still works after a rejected release, crash, or restore), cross-boundary invariants (reboots, clock steps/drift, fork points, `os.fork()`), and restore-vs-`gc` rejection parity on truncated, 1-byte corrupted, trailing-garbage, and count-mismatched inputs.
