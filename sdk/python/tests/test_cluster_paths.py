"""Tests that Cluster.explore resolves relative sites_from paths identically to
other host paths for local vs remote targets."""

import asyncio
import importlib
import json
import os
import sys
import types
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def _import_cluster():
    try:
        from rewind import cluster as mod

        return mod, None
    except ModuleNotFoundError:
        saved = {}
        stubs = {}

        proto_pkg = types.ModuleType("rewind._proto")
        pb2 = types.ModuleType("rewind._proto.cluster_pb2")

        class _Msg:
            def __init__(self, **kwargs):
                for k, v in kwargs.items():
                    setattr(self, k, v)

        pb2.ExploreRequest = _Msg
        pb2.ForwardSpecMsg = _Msg
        proto_pkg.cluster_pb2 = pb2

        grpc_mod = types.ModuleType("rewind.grpc_client")
        grpc_mod.AsyncGrpcClient = object
        grpc_mod.TunnelReader = object
        grpc_mod.TunnelWriter = object

        stubs["rewind._proto"] = proto_pkg
        stubs["rewind._proto.cluster_pb2"] = pb2
        stubs["rewind.grpc_client"] = grpc_mod

        for name, mod in stubs.items():
            saved[name] = sys.modules.get(name)
            sys.modules[name] = mod

        for name in ("rewind.cluster", "rewind.node"):
            saved[name] = sys.modules.get(name)
            sys.modules.pop(name, None)

        cluster_mod = importlib.import_module("rewind.cluster")
        return cluster_mod, saved


class ExploreSitesFromPathTest(unittest.TestCase):
    def setUp(self) -> None:
        self.cluster_mod, self._saved = _import_cluster()
        if self._saved is not None:
            self.addCleanup(self._restore_modules)

    def _restore_modules(self) -> None:
        assert self._saved is not None
        for name, prev in self._saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev

    def _run_explore_capture(
        self,
        is_local: bool,
        sites_from,
        *,
        minimize: bool = False,
        minimize_out=None,
    ):
        captured = {}

        class _FakeStub:
            async def Explore(self, req):
                captured["params"] = json.loads(req.params_json)
                return SimpleNamespace(json=json.dumps({"ok": True}))

        class _FakeGrpc:
            def __init__(self, local: bool) -> None:
                self.is_local_target = local

            async def invoke(self, fn):
                return await fn(_FakeStub())

        c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
        c._grpc = _FakeGrpc(is_local)
        c._seed = 0
        c._epoch = None
        asyncio.run(
            c.explore(
                spec_path="cluster.json",
                sites_from=sites_from,
                minimize=minimize,
                minimize_out=minimize_out,
            )
        )
        return captured["params"]

    def test_local_target_resolves_relative_sites_from_against_cwd(self) -> None:
        params = self._run_explore_capture(
            True,
            ["build/quorum", Path("other/bin"), "/abs/path/bin"],
            minimize=True,
            minimize_out="out/repro.json",
        )
        cwd = os.getcwd()
        self.assertEqual(
            params["sites_from"],
            [
                os.path.join(cwd, "build/quorum"),
                os.path.join(cwd, "other/bin"),
                "/abs/path/bin",
            ],
        )
        self.assertTrue(params["minimize"])
        self.assertEqual(params["minimize_out"], os.path.join(cwd, "out/repro.json"))

    def test_remote_target_keeps_relative_sites_from_for_server_workdir(self) -> None:
        params = self._run_explore_capture(
            False,
            ["build/quorum", Path("other/bin"), "/abs/path/bin"],
            minimize=True,
            minimize_out=Path("out/repro.json"),
        )
        self.assertEqual(
            params["sites_from"],
            ["build/quorum", "other/bin", "/abs/path/bin"],
        )
        self.assertTrue(params["minimize"])
        self.assertEqual(params["minimize_out"], "out/repro.json")


if __name__ == "__main__":
    unittest.main()
