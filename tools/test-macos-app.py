#!/usr/bin/env python3
"""End-to-end verification of a signed Rewind VM.app macOS bundle.

Verifies:
  1. Code signature (`codesign --verify --deep --strict`) and hypervisor entitlement
  2. Bundled CLI (`Contents/MacOS/rewind`) auto-discovers bundled guest Image + initrd
     and does not embed SDK source trees inside `Contents/Resources/sdk`
  3. Repo `rewind.guest` imports cleanly in a stdlib-only Python interpreter
  4. Launching `Contents/MacOS/rewind-app --socket <tmp>` exposes the gRPC API over UDS
     with 0600 permissions, responds to gRPC Ping + ListClusters from the Python SDK
     installed in an isolated venv, and cleans up the socket + daemon on exit.

Usage:
    python3 tools/test-macos-app.py [path/to/Rewind VM.app]
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
REPO_PY_SDK = REPO_ROOT / "sdk/python"


def clean_env() -> dict[str, str]:
    env = dict(os.environ)
    for key in (
        "REWIND_BIN",
        "REWIND_APP",
        "REWIND_KERNEL",
        "REWIND_INITRD",
        "REWIND_CLUSTER_SOCK",
        "REWIND_GRPC_TARGET",
        "REWIND_APP_NO_API",
        "PYTHONPATH",
    ):
        env.pop(key, None)
    return env


def verify_codesign(app: Path) -> None:
    subprocess.run(
        ["codesign", "--verify", "--deep", "--strict", "--verbose=2", str(app)],
        check=True,
    )
    cli = app / "Contents/MacOS/rewind"
    ent = subprocess.run(
        ["codesign", "-d", "--entitlements", "-", str(cli)],
        check=True,
        capture_output=True,
        text=True,
    )
    combined = ent.stdout + ent.stderr
    assert "com.apple.security.hypervisor" in combined, (
        f"missing hypervisor entitlement on bundled CLI:\n{combined}"
    )
    print("[ok] codesign --verify --deep --strict + com.apple.security.hypervisor")


def create_empty_venv(venv_dir: Path) -> Path:
    if shutil.which("uv"):
        subprocess.run(["uv", "venv", str(venv_dir)], check=True, capture_output=True)
    else:
        subprocess.run(
            [sys.executable, "-m", "venv", str(venv_dir)],
            check=True,
            capture_output=True,
        )
    return venv_dir / "bin/python"


def install_sdk_into_venv(venv_py: Path, sdk_src: Path, tmp_dir: Path) -> None:
    # Copy sdk/python to a temp dir before building so we never dirty the git tree.
    copy_dir = tmp_dir / "py-sdk"
    shutil.copytree(
        sdk_src,
        copy_dir,
        ignore=shutil.ignore_patterns(
            "__pycache__", "*.pyc", "*.egg-info", "build", "dist", ".venv", ".pytest_cache"
        ),
    )
    if shutil.which("uv"):
        subprocess.run(
            ["uv", "pip", "install", "--python", str(venv_py), str(copy_dir)],
            check=True,
            capture_output=True,
        )
    else:
        subprocess.run(
            [str(venv_py), "-m", "pip", "install", str(copy_dir)],
            check=True,
            capture_output=True,
        )


def verify_bundled_contents_and_run_uds(app: Path) -> None:
    required = [
        "Contents/Info.plist",
        "Contents/MacOS/rewind-app",
        "Contents/MacOS/rewind",
        "Contents/Resources/AppIcon.icns",
        "Contents/Resources/guest/Image",
        "Contents/Resources/guest/initrd",
        "Contents/Resources/proto/rewind/cluster/v1/cluster.proto",
    ]
    for rel in required:
        p = app / rel
        assert p.exists(), f"missing bundled artifact: {p}"
    assert not (app / "Contents/Resources/sdk").exists(), (
        "SDKs must not be embedded inside Rewind VM.app/Contents/Resources/sdk"
    )

    cli = app / "Contents/MacOS/rewind"
    ver = subprocess.run(
        [str(cli), "--version"],
        env=clean_env(),
        check=True,
        capture_output=True,
        text=True,
    )
    print(f"[ok] bundled CLI version: {ver.stdout.strip()}")

    with tempfile.TemporaryDirectory(prefix="rwd-sdk-venv-") as tmp:
        tmp_path = Path(tmp)
        venv_dir = tmp_path / "venv"
        venv_py = create_empty_venv(venv_dir)

        # Verify rewind.guest imports cleanly in a stdlib-only Python environment
        # BEFORE any host dependencies (grpclib/protobuf) are installed.
        guest_env = clean_env()
        guest_env["PYTHONPATH"] = str(REPO_PY_SDK)
        guest_out = subprocess.run(
            [
                str(venv_py),
                "-c",
                "from rewind.guest import meta, signal, barrier; print(meta.__name__)",
            ],
            env=guest_env,
            check=True,
            capture_output=True,
            text=True,
        )
        assert guest_out.stdout.strip() == "meta", guest_out.stdout
        print("[ok] rewind.guest imports cleanly with stdlib-only Python")

        # Install the repo Python SDK into the isolated venv and run the UDS phase
        # inside that venv so the smoke test requires zero undeclared host packages.
        install_sdk_into_venv(venv_py, REPO_PY_SDK, tmp_path)
        subprocess.run(
            [str(venv_py), str(Path(__file__).resolve()), "--uds-phase", str(app)],
            check=True,
        )

    # Verify early stdin EOF exits cleanly without deadlocking.
    with tempfile.TemporaryDirectory(prefix="rwd-eof-") as tmp:
        sock = Path(tmp) / "eof.sock"
        eof_res = subprocess.run(
            [str(cli), "cluster", "serve", "--socket", str(sock), "--exit-on-stdin-eof"],
            stdin=subprocess.DEVNULL,
            env=clean_env(),
            capture_output=True,
            text=True,
            timeout=5,
        )
        assert eof_res.returncode == 0, (
            f"early stdin EOF exited with {eof_res.returncode}: {eof_res.stderr}"
        )
        assert not sock.exists(), "early stdin EOF left socket behind"
    print("[ok] bundled CLI exits cleanly on immediate stdin EOF")

    # Verify overlong AF_UNIX socket paths (>103 bytes on macOS) are rejected.
    overlong = Path("/tmp") / ("rwd-" + "x" * 115 + ".sock")
    long_res = subprocess.run(
        [str(cli), "cluster", "serve", "--socket", str(overlong)],
        stdin=subprocess.DEVNULL,
        env=clean_env(),
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert long_res.returncode != 0, "expected overlong socket path to fail"
    assert not long_res.stdout.strip(), (
        f"overlong socket should not print ready: {long_res.stdout}"
    )
    print("[ok] bundled CLI rejects overlong AF_UNIX socket paths")


async def verify_app_uds_and_sdk(app: Path) -> None:
    import rewind  # type: ignore[import-not-found]
    from rewind._proto import cluster_pb2  # type: ignore[import-not-found]
    from rewind.grpc_client import AsyncGrpcClient  # type: ignore[import-not-found]

    with tempfile.TemporaryDirectory(prefix="rwd-app-") as tmp:
        sock = Path(tmp) / "rewind.sock"
        env = clean_env()
        env["REWIND_HOME"] = tmp

        app_bin = app / "Contents/MacOS/rewind-app"
        proc = subprocess.Popen(
            [str(app_bin), "--socket", str(sock)],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            deadline = time.monotonic() + 15.0
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    out, err = proc.communicate(timeout=2)
                    raise RuntimeError(
                        f"rewind-app exited early ({proc.returncode}):\n"
                        f"stdout: {out.decode(errors='replace')}\n"
                        f"stderr: {err.decode(errors='replace')}"
                    )
                if sock.exists():
                    break
                await asyncio.sleep(0.1)

            assert sock.exists(), f"UDS socket did not appear at {sock}"

            mode = stat.S_IMODE(sock.stat().st_mode)
            assert mode == 0o600, f"expected 0600 socket permissions, got {oct(mode)}"
            print(f"[ok] Rewind VM.app exposed UDS at {sock} (mode 0600)")

            # Exercise the gRPC API over UDS using the Python SDK.
            client = AsyncGrpcClient(
                rewind_bin=str(app / "Contents/MacOS/rewind"),
                socket_path=str(sock),
            )
            try:
                ping = await client.invoke(
                    lambda s: s.Ping(cluster_pb2.PingRequest())
                )
                assert ping.ok, f"Ping returned ok=False: {ping}"
                print(
                    f"[ok] gRPC Ping over UDS -> ok={ping.ok}, version={ping.version!r}"
                )

                clusters = await client.invoke(
                    lambda s: s.ListClusters(cluster_pb2.Empty())
                )
                parsed = json.loads(clusters.json)
                assert isinstance(parsed, dict) and isinstance(
                    parsed.get("clusters"), list
                ), f"unexpected ListClusters payload: {parsed}"
                print(
                    f"[ok] gRPC ListClusters over UDS -> {len(parsed['clusters'])} clusters"
                )
            finally:
                await client.close()

            # Verify high-level SDK Cluster(socket_path="auto") + default_app_socket().
            old_home = os.environ.get("REWIND_HOME")
            old_sock = os.environ.pop("REWIND_CLUSTER_SOCK", None)
            os.environ["REWIND_HOME"] = tmp
            try:
                discovered = await rewind.discover_app_socket()
                assert discovered == str(sock), (
                    f"discover_app_socket() returned {discovered}, expected {sock}"
                )
                assert rewind.default_app_socket() == str(sock)
                print(f"[ok] SDK discover_app_socket() -> {discovered}")
                async with rewind.Cluster("sdk-check", socket_path="auto") as c:
                    listed = await c.ls()
                    assert isinstance(listed, list), f"unexpected ls(): {listed}"
                    assert c._grpc.endpoint == f"unix://{sock}"
                    # Verify relative host paths preserve caller cwd + .. without lexical collapse.
                    assert c._host_path("cluster.json") == os.path.join(
                        os.getcwd(), "cluster.json"
                    )
                    assert c._host_path("link/../capture.pcap") == os.path.join(
                        os.getcwd(), "link/../capture.pcap"
                    )
                    print(
                        f"[ok] Cluster(socket_path='auto').ls() -> {len(listed)} clusters"
                    )
                # Verify explicit clock with socket_path="auto" does not silently attach to app daemon.
                c_clock = rewind.Cluster("clock-check", socket_path="auto", clock="exits")
                assert c_clock._grpc._auto_socket is True
                assert c_clock._grpc._clock == "exits"
                # Verify explicit clock with explicit socket_path is rejected.
                try:
                    rewind.Cluster("bad-clock", socket_path=str(sock), clock="exits")
                    raise AssertionError(
                        "expected ValueError for clock with explicit socket_path"
                    )
                except ValueError:
                    pass
                print("[ok] SDK clock/cpu validation + relative host path resolution")
            finally:
                if old_home is None:
                    os.environ.pop("REWIND_HOME", None)
                else:
                    os.environ["REWIND_HOME"] = old_home
                if old_sock is not None:
                    os.environ["REWIND_CLUSTER_SOCK"] = old_sock
        finally:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

        # Give rewind cluster serve a brief moment to unlink socket after stdin EOF.
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and sock.exists():
            await asyncio.sleep(0.1)
        assert not sock.exists(), f"stale socket left behind after app exit: {sock}"
        print("[ok] UDS daemon exited cleanly and unlinked socket on SIGTERM")


def verify_cli_install(app: Path) -> None:
    app_bin = app / "Contents/MacOS/rewind-app"
    expected_cli = (app / "Contents/MacOS/rewind").resolve()
    with tempfile.TemporaryDirectory(prefix="rwd-cli-inst-") as tmp:
        fake_home = Path(tmp) / "home"
        fake_home.mkdir()
        rc = fake_home / ".zshrc"
        rc.write_text("export FOO=bar\n", encoding="utf-8")
        dest_dir = fake_home / "my-bin"

        env = clean_env()
        env["HOME"] = str(fake_home)
        env["SHELL"] = "/bin/zsh"

        inst = subprocess.run(
            [str(app_bin), "--install-cli", str(dest_dir)],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        link = dest_dir / "rewind"
        assert link.is_symlink(), f"expected symlink at {link}"
        assert link.resolve() == expected_cli, (
            f"symlink points to {link.resolve()}, expected {expected_cli}"
        )
        # Installer never mutates user dotfiles; prints copyable PATH hint instead.
        assert rc.read_text(encoding="utf-8") == "export FOO=bar\n", (
            "CLI installer must not mutate user dotfiles"
        )
        assert 'export PATH="$HOME/my-bin:$PATH"' in inst.stdout, inst.stdout

        # Running the installed symlink with clean env must auto-discover bundled guest.
        ver = subprocess.run(
            [str(link), "--version"],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        assert ver.stdout.strip().startswith("rewind "), ver.stdout

        # Re-installing is idempotent.
        subprocess.run(
            [str(app_bin), "--install-cli", str(dest_dir)],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        assert rc.read_text(encoding="utf-8") == "export FOO=bar\n"

        # Uninstalling removes the symlink and leaves dotfiles untouched.
        subprocess.run(
            [str(app_bin), "--uninstall-cli", str(dest_dir)],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        assert not link.exists() and not link.is_symlink()
        assert rc.read_text(encoding="utf-8") == "export FOO=bar\n"
        print("[ok] --install-cli / --uninstall-cli symlink + PATH hint (dotfiles untouched)")


def main() -> int:
    if len(sys.argv) >= 3 and sys.argv[1] == "--uds-phase":
        app = Path(sys.argv[2]).resolve()
        asyncio.run(verify_app_uds_and_sdk(app))
        return 0

    app = Path(sys.argv[1] if len(sys.argv) > 1 else "dist/Rewind VM.app").resolve()
    assert app.is_dir(), f"app bundle not found at {app}"
    verify_codesign(app)
    verify_bundled_contents_and_run_uds(app)
    verify_cli_install(app)
    verify_codesign(app)
    print("ALL CHECKS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
