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

Choose an epoch later than the newest file in the sources. stdenv takes
`SOURCE_DATE_EPOCH` from the newest source file that is not newer than the
build's root directory, and the root directory carries the VM's clock. A
source file dated after the epoch is therefore not counted, as a file the
build generated is not.

Counter time requires an exact branch counter. On AMD, the NixOS option
`programs.rewind.amdBranchCounterWorkaround = true` enables the counter
and makes its marker available in Nix's sandbox. On another distribution,
run `sudo rewind pmu enable` and add `extra-sandbox-paths = /run/rewind?`
to `nix.conf`. Rewind reads the PMUs of the host in sysfs. With
`programs.rewind.enable = true`, the NixOS module puts them in the
sandbox. On another distribution, add `/sys/bus/event_source?`,
`/sys/devices/cpu?`, `/sys/devices/cpu_core?`, `/sys/devices/cpu_atom?`
and `/sys/devices/cpu_lowpower?` to `extra-sandbox-paths`. Without them,
Rewind refuses a hybrid Intel host and names these paths.
[Time inside the VM](pmu.md) explains the clock models.

Each build has a new home, so each build runs the self-test of the
counter, which takes about one second. With `programs.rewind.systemFeature`
set, the NixOS module runs `rewind pmu selftest` one time at boot. That
command keeps the verdict in `/run/rewind/pmu-selftest`, which builds read
in place of their own self-test. On another distribution, run
`sudo rewind pmu selftest` after each boot, after `rewind pmu enable`.

The machine settings are stored in `rewindFlags`, with defaults written
out. `rewind build` refuses a missing epoch, an automatic clock, a host
CPU model, or an unspecified CPU vendor. The vendor comes from `--vendor`
or the derivation's `x86_64-rewind-amd` or `x86_64-rewind-intel` system.

## Runtime identity

Both functions add `rewindRuntime`, the store path of the Rewind package.
Nix includes that package in the derivation's inputs. The package pins the
VM executable, kernel and initrd; upgrading it changes the derivation and
its output paths.

`rewind build` checks that the running package matches `rewindRuntime`
before starting the VM. It loads the kernel and initrd from that package,
so `REWIND_KERNEL` and `REWIND_INITRD` overrides cannot change a pinned
build. Those overrides still work for interactive commands such as
`rewind run`.

## Store layers

Each build packs its input closure into an image. Builds that share most
of a closure, such as checks of one project, can share it as a store
layer. `storeLayer name rootPaths` packs the closure of `rootPaths` into
an image with `rewind layer`, which packs it as `rewind` packs a run's own
image. The layer is packed by a builder, a remote one included, and never
fetched from a binary cache, which would download a second copy of a
closure the builds have already:

```nix
let
  base = rewindLib.storeLayer "base" [ pkgs.python3 pkgs.coreutils ];
in
rewindLib.inRewind { epoch = 1790985600; layers = [ base ]; } drv
```

Both functions put the layers in `rewindLayers`, separated by spaces. The
layers are not machine settings, so they are not in `rewindFlags`.
`rewind build` mounts each layer below the build's own image, and the
build's image then holds only the paths that no layer holds. The first
layer is the uppermost. `rewind nix --layer IMAGE` does the same for a
`rewind nix` run, and `rewind check --layer IMAGE` for each run of its
search. The builder sees every path of its layers in
`/nix/store`, also the paths its derivation does not name.

A layer is part of the run: the run's identity includes the hash of each
layer, and `rewind export` packs the layers with the run's image. A run
names its layers by path, so every command that boots or restores the run
hashes each layer first and refuses one that changed since the run was
recorded.
A derivation with no layers has no `rewindLayers` attribute.

## Networks

A build can be one machine of a network, as a NixOS test with more than
one node is. `nodes` in the first argument lists the machines. Node 0 is
the build itself and gives only `vlans`. Each other node is a peer: it
boots `boot` as PID 1, with `mem` MiB of memory (default 1024) and one NIC
on each of its `vlans`. Machines with a VLAN in common are on one link.
The MAC of each NIC is `52:54:00:12:<vlan>:<number>`, as QEMU gives it in
a NixOS test. A node can give its `number`, for example the `nodeNumber`
of a NixOS test node; node `i` has the number `i + 1` otherwise. Two
nodes cannot have one number:

```nix
rewindLib.inRewind {
  epoch = 1790985600;
  nodes = [
    { vlans = [ 1 ]; }
    { boot = "${server}/init"; vlans = [ 1 ]; }
  ];
} client
```

Both functions put the nodes in `rewindNodes` as a JSON list. Each `boot`
must be a store path in an input of the derivation, so the hash of the
derivation covers each peer. A peer boots from the store image of the
run, and its seed comes from the seed of the run and the index of the
peer. Each link adds a latency, so that each machine can run that far
ahead of the others before it waits for them. The latency is 100 us, or
the number of nanoseconds in the `rewindLatencyNs` attribute of the
derivation. A higher latency makes fewer waits, thus a faster run, but
a frame then arrives later in virtual time.

Rewind records each machine with its turns: the steps at which a frame
came in, and the frames. Node 0 is the run. Peer `i` is a run of its own
in `peers/<i>` in the directory of the run, and its manifest names the
run in `peer_of`. `rewind` finds it as `<run>/peers/<i>`, for example
`rewind replay @/peers/0`. A replay of a machine runs that machine alone
and gives it the same frames at the same steps, so the other machines do
not run again. A peer that did not stop when node 0 stopped ends there,
with the stop `ended`. A network run takes no keyframes, so each replay
starts from the boot. An export of the run holds node 0 only; export a
peer as `<run>/peers/<i>`.
A derivation of one machine has no `rewindNodes` attribute.

## Containers

A derivation that names `uid-range` in `requiredSystemFeatures` gets the
sandbox nix-daemon gives such a build. Its builder runs in user, mount,
network, cgroup and PID namespaces of its own, as PID 1 of the PID
namespace, in a root it owns. The user namespace maps 65536 ids,
starting at 872415232 outside, as nix-daemon's auto-allocate-uids does,
and the builder is uid 0 and gid 0 inside it. The builder owns a cgroup
and sees it at `/sys/fs/cgroup`. It is root only over its own
namespaces: it cannot remount the guest's store, write the guest's
sysctls or open Rewind's devices. Other builds run as the build user in
init's namespaces, and their guest has no cgroup hierarchy mounted.

The guest kernel has user namespaces, veth, bridge, dummy and TUN
devices, and nf_tables. Init gives /dev/net/tun the mode 0666, as udev
does on a host, so root of the build's user namespace can open it. Thus
a builder can start containers with `systemd-nspawn`, for example a
NixOS test that defines `containers` but no `nodes`. The NixOS firewall
works in such a container with `iptables-nft` or with
`networking.nftables`. The kernel also keeps x86_64_defconfig's legacy
iptables filter table.

A build that needs more of the kernel gives a Kconfig fragment in
`kernelConfig`, next to the machine:

```nix
inRewind {
  epoch = 1790985600;
  kernelConfig = ''
    CONFIG_WIREGUARD=y
  '';
} drv
```

The fragment has the form of the kernel's `.config` and is merged over
Rewind's own config, which it cannot change: the guest keeps one CPU and
no modules, so a driver must be built in (`=y`). The kernel build fails
if a line does not take. Rewind tests only its own config, so the author
of a fragment tests that the guest stays deterministic with it. For
`onRewind`, configure the external builder with
`rewind.packages.x86_64-linux.rewind.withKernelConfig` of the same
fragment.

`inRewind` and `onRewind` take `uid-range` out of the features the host
must have and name the sandbox in the `rewindSandbox` attribute, since
the VM gives the sandbox whatever the host's Nix can do. The host needs
neither auto-allocate-uids nor `uid-range` in its `system-features`.

A derivation can name a program in the `rewindBoot` attribute, for
example the `init` of a NixOS system. The path must be absolute. Init
then executes that program as PID 1 of the VM, and the builder runs as
root next to it, so that the builder can control the services of that
system. Before init executes the program, it forks a helper that waits
for the builder, writes its exit status, and powers off the VM. Init
names the helper in a mark, so the host accepts the marks of the helper
as those of init.

After that mark, the host does not accept marks from PID 1, because the
program that runs as PID 1 comes from the derivation. But a derivation
with `rewindBoot` has fewer guarantees: the builder is root of the VM, so
it can write marks as the helper, for example with ptrace. The host then
reports what the job writes: its exit status, the hashes of its outputs
and the answers of `rewind files` and `rewind cat`. Root of the VM can
also open Rewind's devices. The guest kernel offers no port access and no
kexec, so root cannot write the monitor's ports or replace the kernel,
and the images and layers are read-only to the guest. The kernel has no
msr device and no `/dev/mem` either, through which root would read the
host's time from KVM. Without `rewindBoot`, the builder is not root of
the VM and these guarantees stay. A derivation with `rewindBoot` cannot
also ask for the uid-range sandbox.

The run ends when the builder does. A system that shuts down or reboots
itself, as `machine.shutdown()` in a NixOS test does, stops every
process, the helper among them, and the run ends without the builder's
exit status.

A NixOS system boots this way from stage 2, since Rewind's initramfs
takes the place of the system's. Import the flake's
`nixosModules.rewindBoot` into the system and give the derivation
`rewindBoot = "${system.config.system.build.toplevel}/init"`. The module
turns off the system's initramfs, so that stage 2 activates the system
and sets up `/etc`: without this, systemd finds no `default.target`. It
also keeps the store writable, so that the builder can write its
outputs, and turns off the boot loader.

## The builder wrapper

`inRewind machine drv` replaces `drv`'s builder with a script that starts
Rewind inside Nix's sandbox. The derivation remains `x86_64-linux` and asks
for the `kvm` and `rewind-<vendor>` system features. Rewind also checks the
host CPU's vendor before running the build.

The script describes the original builder and its input closure to
`rewind build`. The guest store contains that closure. Host-specific
`sandbox-paths` stay outside the guest. The build directory is `/build`,
so Nix's sandbox must be enabled.

Multiple outputs and `__structuredAttrs` are supported. Rewind copies each
output directly from the guest's file-tree stream into the path Nix
assigned. Exporting an archive is a separate operation. Fixed-output
derivations are refused by `inRewind` because the VM has no network.

## The external builder

`onRewind machine drv` keeps the original builder and changes `system` to
`x86_64-rewind-<vendor>`. Nix hands the build to the program configured in
its experimental
[external-builders](https://nix.dev/manual/nix/latest/command-ref/conf-file.html#conf-external-builders)
setting. Nix does not put its usual sandbox around the external builder.

```nix
rewind.lib.x86_64-linux.onRewind {
  epoch = 1790985600;
  clock = "exits";
  vendor = "amd";
} pkgs.hello
```

For a daemon, configure `nix.conf` with the same Rewind package used by the
client's flake. Replace the example program path with that package's actual
store path:

```
extra-experimental-features = external-builders
external-builders = [{"systems":["x86_64-rewind-amd"],"program":"/nix/store/<hash>-rewind/bin/rewind","args":["build","--external-builder"]}]
```

The daemon must be configured by its administrator; a client cannot set
`external-builders` for it. If the configured package differs from the
recipe's `rewindRuntime`, the build fails with both paths in the error.
Update the configuration to the package the recipe names. One configured
runtime serves recipes pinned to that runtime.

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

For a retained run, `rewind files RUN STEP PATH` lists a directory and
`rewind cat RUN STEP PATH --archive tar` streams its tree. For example,
with the run id, step and output path assigned to shell variables:

```sh
set -o pipefail
mkdir -p ./extracted
rewind cat "$run" "$step" "$output" --archive tar | tar -xf - -C ./extracted
```

The tar contains the path under its last component, with the VM's
permissions, numeric owners and modification times. Links are preserved; devices, sockets and pipes are omitted with a
warning. Check Rewind's exit status: tar can accept a stream cut short at
an entry boundary, which is why the pipeline uses `pipefail`.
