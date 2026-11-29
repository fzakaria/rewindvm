#!/usr/bin/env python3
"""End-to-end verification of a signed Rewind.app macOS bundle.

Verifies:
  1. Code signature (`codesign --verify --deep --strict`) and hypervisor entitlement
  2. Bundled CLI (`Contents/MacOS/rewind`) auto-discovers bundled guest Image + initrd
  3. Bundled Python SDK (`Contents/Resources/sdk/python`) auto-discovers bundled CLI
  4. Launching `Contents/MacOS/rewind-app --socket <tmp>` exposes the gRPC API over UDS
     with 0600 permissions, writes `api.json`, responds to gRPC Ping + ListClusters
     from the bundled Python SDK, and cleans up the socket + daemon on exit.

Usage:
    python3 tools/test-macos-app.py [path/to/Rewind.app]
"""

from __future__ import annotations

import asyncio
import json
import os
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path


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


def verify_bundled_contents(app: Path) -> None:
    required = [
        "Contents/Info.plist",
        "Contents/MacOS/rewind-app",
        "Contents/MacOS/rewind",
        "Contents/Resources/AppIcon.icns",
        "Contents/Resources/guest/Image",
        "Contents/Resources/guest/initrd",
        "Contents/Resources/proto/rewind/cluster/v1/cluster.proto",
        "Contents/Resources/sdk/python/rewind/__init__.py",
        "Contents/Resources/sdk/c/rewind.h",
        "Contents/Resources/sdk/go/rewind.go",
        "Contents/Resources/sdk/rust/Cargo.toml",
        "Contents/Resources/sdk/sh/rewind.sh",
    ]
    for rel in required:
        p = app / rel
        assert p.exists(), f"missing bundled artifact: {p}"

    cli = app / "Contents/MacOS/rewind"
    ver = subprocess.run(
        [str(cli), "--version"],
        env=clean_env(),
        check=True,
        capture_output=True,
        text=True,
    )
    print(f"[ok] bundled CLI version: {ver.stdout.strip()}")


async def verify_app_uds_and_sdk(app: Path) -> None:
    sdk_py = app / "Contents/Resources/sdk/python"
    sys.path.insert(0, str(sdk_py))
    import rewind  # type: ignore[import-not-found]
    from rewind._proto import cluster_pb2  # type: ignore[import-not-found]
    from rewind.grpc_client import AsyncGrpcClient  # type: ignore[import-not-found]

    # Clear REWIND_BIN to verify bundled SDK finds the CLI inside Rewind.app.
    old_bin = os.environ.pop("REWIND_BIN", None)
    try:
        found = Path(rewind.find_rewind_bin()).resolve()
        expected = (app / "Contents/MacOS/rewind").resolve()
        assert found == expected, f"find_rewind_bin() returned {found}, expected {expected}"
        print(f"[ok] bundled SDK find_rewind_bin() -> {found}")
    finally:
        if old_bin is not None:
            os.environ["REWIND_BIN"] = old_bin

    with tempfile.TemporaryDirectory(prefix="rwd-app-") as tmp:
        sock = Path(tmp) / "rewind.sock"
        api_json = Path(tmp) / "api.json"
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
                if sock.exists() and api_json.exists():
                    break
                await asyncio.sleep(0.1)

            assert sock.exists(), f"UDS socket did not appear at {sock}"
            assert api_json.exists(), f"api.json did not appear at {api_json}"

            mode = stat.S_IMODE(sock.stat().st_mode)
            assert mode == 0o600, f"expected 0600 socket permissions, got {oct(mode)}"
            meta = json.loads(api_json.read_text(encoding="utf-8"))
            assert meta["socket"] == str(sock), f"unexpected api.json: {meta}"
            print(f"[ok] Rewind.app exposed UDS at {sock} (mode 0600) + api.json")

            # Exercise the gRPC API over UDS using the bundled Python SDK!
            client = AsyncGrpcClient(
                rewind_bin=str(app / "Contents/MacOS/rewind"),
                socket_path=str(sock),
            )
            try:
                ping = await client.invoke(
                    lambda s: s.Ping(cluster_pb2.PingRequest())
                )
                assert ping.ok, f"Ping returned ok=False: {ping}"
                print(f"[ok] gRPC Ping over UDS -> ok={ping.ok}, version={ping.version!r}")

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
                discovered = rewind.default_app_socket()
                assert discovered == str(sock), (
                    f"default_app_socket() returned {discovered}, expected {sock}"
                )
                print(f"[ok] bundled SDK default_app_socket() -> {discovered}")
                async with rewind.Cluster("sdk-check", socket_path="auto") as c:
                    listed = await c.ls()
                    assert isinstance(listed, list), f"unexpected ls(): {listed}"
                    print(
                        f"[ok] Cluster(socket_path='auto').ls() -> {len(listed)} clusters"
                    )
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
        print("[ok] UDS daemon exited cleanly and unlinked socket on app shutdown")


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

        subprocess.run(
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
        rc_text = rc.read_text(encoding="utf-8")
        assert 'export PATH="$HOME/my-bin:$PATH" # Added by Rewind VM' in rc_text, rc_text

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
        assert rc.read_text(encoding="utf-8").count("# Added by Rewind VM") == 1

        # Uninstalling removes the symlink and cleans the PATH entry.
        subprocess.run(
            [str(app_bin), "--uninstall-cli", str(dest_dir)],
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        assert not link.exists() and not link.is_symlink()
        assert rc.read_text(encoding="utf-8") == "export FOO=bar\n"
        print("[ok] --install-cli / --uninstall-cli symlink + PATH rc update verified")


def main() -> int:
    app = Path(sys.argv[1] if len(sys.argv) > 1 else "dist/Rewind VM.app").resolve()
    assert app.is_dir(), f"app bundle not found at {app}"
    verify_codesign(app)
    verify_bundled_contents(app)
    verify_cli_install(app)
    asyncio.run(verify_app_uds_and_sdk(app))
    # Re-verify codesign AFTER importing the bundled Python SDK to ensure
    # Python did not write __pycache__ files into the sealed app bundle.
    verify_codesign(app)
    print("ALL CHECKS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
