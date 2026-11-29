# quorum (examples/cluster/quorum), the replicated key-value store with
# bugs planted in it that examples/cluster/quorum_explore.py and
# tools/explore_bench.py explore. `quorum` counts every edge of the
# program and of its crates (not the standard library's, which comes
# built) in Rewind's coverage region, with rustc's inline 8-bit sanitizer
# counters and the Rust SDK's `sancov` feature; `quorum-plain` has only its
# probes and BUGGIFY sites.
{ pkgs }:
let
  lib = pkgs.lib;
  build =
    { pname, sancov }:
    pkgs.rustPlatform.buildRustPackage {
      inherit pname;
      version = "0.1.0";
      src = lib.fileset.toSource {
        root = ../.;
        fileset = lib.fileset.unions [
          ../examples/cluster/quorum/Cargo.toml
          ../examples/cluster/quorum/Cargo.lock
          ../examples/cluster/quorum/src
          ../sdk/rust/Cargo.toml
          ../sdk/rust/src
        ];
      };
      buildAndTestSubdir = "examples/cluster/quorum";
      cargoRoot = "examples/cluster/quorum";
      cargoLock.lockFile = ../examples/cluster/quorum/Cargo.lock;
      buildFeatures = lib.optional sancov "sancov";
      # The target's crates only: with an explicit --target, which the
      # nixpkgs build passes, RUSTFLAGS leaves build scripts and proc
      # macros alone.
      env = lib.optionalAttrs sancov {
        RUSTFLAGS = lib.concatStringsSep " " [
          "-Cpasses=sancov-module"
          "-Cllvm-args=-sanitizer-coverage-level=3"
          "-Cllvm-args=-sanitizer-coverage-inline-8bit-counters"
          "-Cllvm-args=-sanitizer-coverage-pc-table"
          "-Clink-arg=-Wl,-T,${../sdk/c/rewind-cov.ld}"
        ];
      };
      meta = {
        description = "A small replicated key-value store with bugs planted in it";
        license = lib.licenses.mit;
        mainProgram = "quorum";
      };
    };
in
{
  quorum = build {
    pname = "quorum";
    sancov = true;
  };
  quorum-plain = build {
    pname = "quorum-plain";
    sancov = false;
  };
}
