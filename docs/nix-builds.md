# Nix build reference

The flake exports `lib.x86_64-linux.inRewind` and
`lib.x86_64-linux.onRewind`. Both take machine settings followed by a
derivation. Start with the [deterministic derivations
tutorial](tutorial-derivations.md) for an `inRewind` example.

## Machine settings

Both functions accept the same settings:

| Argument   | Default       | Meaning                                                        |
| ---------- | ------------- | -------------------------------------------------------------- |
| `epoch`    | Required      | Wall clock at boot, in seconds since the Unix epoch            |
| `seed`     | `0`           | Seed of the kernel's randomness                                |
| `schedule` | `0`           | Thread schedule; 0 is the unperturbed schedule                 |
| `clock`    | `"branches"`  | `"branches"` counts guest work; `"exits"` advances at VM exits |
| `cpu`      | `"v3-compat"` | `"v3"`, or v3 less ERMS and PREFETCHW, for hosts lacking them  |
| `vendor`   | `"amd"`       | CPU vendor of the builder: `"amd"` or `"intel"`                |
| `cores`    | `1`           | Reported CPU count and `NIX_BUILD_CORES`                       |
| `mem`      | `1024`        | Guest memory in MiB, including build files, at most 32 GiB     |

Choose an epoch later than the newest file in the sources. stdenv does
not count a source file dated after the VM's clock when it sets
`SOURCE_DATE_EPOCH`.

The `"branches"` clock needs an exact branch counter that the build can
see inside Nix's sandbox. On NixOS, the `programs.rewind` module [sets
that up](pmu.md#every-boot-on-nixos). On another distribution, add the
host's counter paths to `nix.conf`:

```
extra-sandbox-paths = /run/rewind? /sys/bus/event_source? /sys/devices/cpu? /sys/devices/cpu_core? /sys/devices/cpu_atom? /sys/devices/cpu_lowpower?
```

On AMD, also run `sudo rewind pmu enable` after each boot. Running
`sudo rewind pmu selftest` after that saves each build the self-test of
the counter, which takes about one second.

The settings are stored in the derivation's `rewindFlags`, with defaults
written out. `rewind build` refuses a missing epoch, an automatic clock, a
host CPU model, or an unspecified CPU vendor.

## Runtime identity

Both functions add `rewindRuntime`, the store path of the Rewind package,
to the derivation. The package pins the VM executable, kernel and initrd,
so upgrading it changes the derivation and its output paths. `rewind
build` refuses to run from another package and ignores the
`REWIND_KERNEL` and `REWIND_INITRD` overrides.

## Store layers

Each build packs its input closure into an image. Builds that share most
of a closure, such as the checks of one project, can share it as a store
layer:

```nix
let
  base = rewindLib.storeLayer "base" [ pkgs.python3 pkgs.coreutils ];
in
rewindLib.inRewind { epoch = 1790985600; layers = [ base ]; } drv
```

`storeLayer name rootPaths` packs the closure of `rootPaths` into an
image. The build's own image then holds only the paths that no layer
holds. The builder sees every path of its layers in `/nix/store`,
including paths its derivation does not name.

`rewind nix`, `rewind run --store-path` and `rewind check` take the same
images with `--layer IMAGE`. A run's identity includes the hash of each
layer, and `rewind export` packs the layers with the run.

## Containers

A derivation that names `uid-range` in `requiredSystemFeatures` gets the
sandbox nix-daemon gives such a build. The builder is uid 0 in user,
mount, network, cgroup and PID namespaces of its own, with 65536 ids
mapped and a cgroup at `/sys/fs/cgroup`. It can start containers with
`systemd-nspawn`, for example a NixOS test that defines `containers` but
no `nodes`.

The VM provides the sandbox, so the host needs neither
`auto-allocate-uids` nor `uid-range` in its `system-features`.

The guest kernel has user namespaces, veth, bridge, dummy and TUN
devices, and nf_tables. The NixOS firewall works in a container with
`iptables-nft` or `networking.nftables`.

## Kernel options

A build that needs more of the kernel gives a Kconfig fragment in
`kernelConfig`, next to the machine settings:

```nix
inRewind {
  epoch = 1790985600;
  kernelConfig = ''
    CONFIG_WIREGUARD=y
  '';
} drv
```

The fragment is merged over Rewind's own config, which it cannot change.
The guest has no modules, so a driver must be built in (`=y`), and the
kernel build fails if a line does not take. Rewind tests only its own
config, so the author of a fragment tests that the guest stays
deterministic with it. For `onRewind`, configure the external builder
with `rewind.packages.x86_64-linux.rewind.withKernelConfig` of the same
fragment.

## Boot a system

A derivation can name a program in `rewindBoot`, by absolute path. The
program runs as PID 1 of the VM, and the builder runs as root next to it,
so the builder can control the services of that system. For a NixOS
system, import the flake's `nixosModules.rewindBoot` and set:

```nix
rewindBoot = "${system.config.system.build.toplevel}/init";
```

The run ends when the builder does. A system that shuts down or reboots
itself, as `machine.shutdown()` in a NixOS test does, ends the run
without the builder's exit status.

The builder is root of the VM, so it can forge what the host reports
about the build: the exit status, the output hashes, and the answers of
`rewind files` and `rewind cat`. [Design](design.md#root-in-a-build)
lists what root can and cannot reach. A derivation with `rewindBoot`
cannot also ask for the `uid-range` sandbox.

## The builder wrapper

`inRewind machine drv` replaces `drv`'s builder with a script that runs
`rewind build` inside Nix's sandbox. The derivation remains `x86_64-linux`
and asks for the `kvm` and `rewind-<vendor>` system features.

The guest store holds the input closure of the original builder.
Host-specific `sandbox-paths` stay outside the guest. The build directory
is `/build`, so Nix's sandbox must be enabled. Multiple outputs and
`__structuredAttrs` are supported. Fixed-output derivations are refused
because the VM has no network.

## The external builder

`onRewind machine drv` keeps the original builder and changes `system` to
`x86_64-rewind-<vendor>`. Nix hands the build to the program configured in
its experimental
[external-builders](https://nix.dev/manual/nix/latest/command-ref/conf-file.html#conf-external-builders)
setting, without its usual sandbox.

```nix
rewind.lib.x86_64-linux.onRewind {
  epoch = 1790985600;
  clock = "exits";
  vendor = "amd";
} pkgs.hello
```

The daemon's administrator configures `nix.conf` with the store path of
the Rewind package that the client's flake uses:

```
extra-experimental-features = external-builders
external-builders = [{"systems":["x86_64-rewind-amd"],"program":"/nix/store/<hash>-rewind/bin/rewind","args":["build","--external-builder"]}]
```

If that package differs from the recipe's `rewindRuntime`, the build
fails with both paths in the error.

Use `inRewind` with a stock daemon. `onRewind` requires the experimental
interface on every builder, and nixpkgs does not treat the Rewind systems
as native platforms.

## Inspect and export a recorded build

Nix removes an `inRewind` build's recording with its sandbox. `rewind nix`
records a separate run that you can inspect:

```console
$ rewind nix .#my-package --epoch 1790985600 --cpu v3-compat --clock exits
```

This builds the original derivation. Its output paths and environment
differ from the wrapped derivation's, so a failure in `inRewind` may need
more work to reproduce here.

`rewind files RUN STEP PATH` lists a directory of the run, and
`rewind cat RUN STEP PATH --archive tar` streams its tree:

```sh
set -o pipefail
mkdir -p ./extracted
rewind cat "$run" "$step" "$output" --archive tar | tar -xf - -C ./extracted
```

The tar holds the path under its last component, with the VM's
permissions, numeric owners, modification times and links. Devices,
sockets and pipes are omitted with a warning. tar can accept a stream cut
short at an entry boundary, which is why the pipeline uses `pipefail`.
