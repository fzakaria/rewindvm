# `lib.<system>`: derivations built inside Rewind, with the machine written
# down in the derivation (docs/nix-builds.md).
#
# Both functions take the machine first and a derivation second, and return
# the derivation with its builder running in the VM. The machine lands in
# the derivation as the `rewindFlags` attribute, the options `rewind run`
# takes for one, so the derivation's hash covers the clock, the seed and
# the schedule as it covers the compiler. `rewind build` reads the
# attribute and takes its machine from nowhere else.
#
#   inRewind { epoch = 1790985600; } pkgs.hello
#
# A `layers` list in the first argument names store layers (`storeLayer`)
# for the VM to mount below the build's own image. It is not part of the
# machine: the layers go into `rewindLayers`, not `rewindFlags`.
#
# A `kernelConfig` string in the first argument is a Kconfig fragment for
# the guest kernel (nix/kernel.nix). The derivation then pins a Rewind
# package with that kernel in `rewindRuntime`.
#
# A `nodes` list in the first argument makes the build one machine of a
# network. Node 0 is the build: it gives only `vlans`, the VLANs of its
# NICs. Each other node is a peer that boots `boot` as PID 1, with `mem`
# MiB of memory (default 1024) and a NIC on each of its `vlans`. Each node
# can give the `number` in the last byte of its MACs, as a NixOS test
# numbers its nodes; node `i` has the number `i + 1` otherwise. The
# nodes go into `rewindNodes`, and the hash of the derivation covers each
# `boot`. Rewind records the turns of each node: node 0 in the run, and
# each peer in `peers/<i>` of the run (docs/nix-builds.md).
#
#   inRewind {
#     epoch = 1790985600;
#     nodes = [
#       { vlans = [ 1 ]; }
#       { boot = "${server}/init"; vlans = [ 1 ]; }
#     ];
#   } client
#
# Import the file with another `pkgs` to take bash, jq and closureInfo
# from that nixpkgs instead of this flake's.
{ pkgs, rewind }:
let
  inherit (pkgs) lib;

  # The CPU vendors a run can be for. The guest's fixed CPU model keeps
  # the host's vendor, so the two make different runs of one derivation.
  vendors = [
    "amd"
    "intel"
  ];

  # The system feature with which a derivation asks for nix-daemon's
  # uid-range sandbox: root of namespaces of its own, with a cgroup it can
  # start containers in.
  uidRange = "uid-range";

  # Whether `drv` asks for the uid-range sandbox, as a NixOS test with
  # containers does. The VM gives `drv`'s builder that sandbox whatever the
  # host's Nix can do, so both routes move the request from the features
  # the host must have to the `rewindSandbox` attribute.
  uidRangeAsked = drv: lib.elem uidRange (drv.drvAttrs.requiredSystemFeatures or [ ]);

  # The features `drv` asks of the host, less uid-range.
  hostFeatures = drv: lib.remove uidRange (drv.drvAttrs.requiredSystemFeatures or [ ]);

  # The machine's arguments, with the defaults of the ones left out.
  machineOf =
    {
      # The VM's wall clock at boot, in seconds since the Unix epoch.
      # Required: rewind's own default is the start of today.
      epoch,
      # Seeds the VM's randomness.
      seed ? 0,
      # The thread schedule; 0 is the unperturbed one.
      schedule ? 0,
      # What moves the VM's clock besides exits: the work done inside the
      # VM, counted by the builder's branch counter ("branches"), or
      # nothing ("exits").
      clock ? "branches",
      # The CPU the VM sees: x86-64-v3 ("v3"), or the same without ERMS and
      # PREFETCHW ("v3-compat"), which every machine that can show v3 can show.
      cpu ? "v3-compat",
      # The CPU vendor of the machines the derivation builds on.
      vendor ? "amd",
      # The CPUs programs in the VM are told it has, and the build's
      # NIX_BUILD_CORES. The VM has one vCPU however many it reports.
      cores ? 1,
      # The VM's memory in MiB. The build directory and the outputs are
      # kept in memory too.
      mem ? 1024,
    }:
    assert lib.assertMsg (builtins.isInt epoch) "rewind: epoch is seconds since the Unix epoch";
    assert lib.assertOneOf "clock" clock [
      "branches"
      "exits"
    ];
    assert lib.assertOneOf "cpu" cpu [
      "v3"
      "v3-compat"
    ];
    assert lib.assertOneOf "vendor" vendor vendors;
    {
      inherit
        epoch
        seed
        schedule
        clock
        cpu
        vendor
        cores
        mem
        ;
    };

  # The script `inRewind` makes the builder, as a store path of its own: a
  # path into this repository's source would make the whole source an
  # input of every derivation the function rewrites.
  script = builtins.path {
    name = "in-rewind.sh";
    path = ./in-rewind.sh;
  };

  # The machine, the layers, the nodes and the Rewind package of a
  # function's first argument.
  split = args: {
    machine = machineOf (
      removeAttrs args [
        "layers"
        "kernelConfig"
        "nodes"
      ]
    );
    layers = args.layers or [ ];
    rewind =
      if (args.kernelConfig or "") == "" then rewind else rewind.withKernelConfig args.kernelConfig;
    nodes = args.nodes or [ ];
  };

  # Node `index` of a `nodes` list as `rewind build` reads it. Node 0 is
  # the build, which boots its own builder with the memory of the machine.
  nodeOf =
    index: node:
    let
      name = "rewind: node ${toString index}";
      allowed =
        if index == 0 then
          [
            "number"
            "vlans"
          ]
        else
          [
            "boot"
            "mem"
            "number"
            "vlans"
          ];
      unknown = lib.subtractLists allowed (lib.attrNames node);
    in
    assert lib.assertMsg (unknown == [ ]) (
      "${name} gives ${lib.concatStringsSep ", " unknown}, but takes only ${lib.concatStringsSep ", " allowed}"
      + lib.optionalString (index == 0) "; node 0 is the build itself"
    );
    assert lib.assertMsg (index == 0 || node ? boot) "${name} gives no boot";
    assert lib.assertMsg (lib.all builtins.isInt (node.vlans or [ ])) "${name}: vlans are numbers";
    assert lib.assertMsg (builtins.isInt (node.number or 1)) "${name}: number is a number";
    node
    # Interpolation keeps the context of `boot`, so its derivation is an
    # input of the build.
    // lib.optionalAttrs (node ? boot) { boot = "${node.boot}"; };

  # The nodes as `rewind build` reads them, or no attribute at all, so a
  # derivation of one machine keeps its hash.
  nodesAttr =
    nodes:
    assert lib.assertMsg (builtins.isList nodes) "rewind: nodes is a list";
    lib.optionalAttrs (nodes != [ ]) {
      rewindNodes = builtins.toJSON (lib.imap0 nodeOf nodes);
    };

  # The layers as `rewind build` reads them, or no attribute at all, so a
  # derivation with no layers keeps the hash it had before layers.
  layersAttr =
    layers:
    lib.optionalAttrs (layers != [ ]) {
      rewindLayers = lib.concatMapStringsSep " " toString layers;
    };

  # A machine as the options `rewind run` takes for one. Every option is
  # written out, so a default that changes in rewind changes no build.
  flagsOf =
    machine:
    lib.concatStringsSep " " [
      "--epoch ${toString machine.epoch}"
      "--seed ${toString machine.seed}"
      "--schedule ${toString machine.schedule}"
      "--cpu ${machine.cpu}"
      "--clock ${machine.clock}"
      "--cores ${toString machine.cores}"
      "--mem ${toString machine.mem}"
    ];
in
{
  # `storeLayer name rootPaths` is an image of the closure of `rootPaths`,
  # packed as `rewind` packs a run's own image. Give it in `layers` to the
  # builds that share the closure: each build then packs only the paths
  # that the layer does not hold. Paths that change often belong in the
  # build's own image, not in a layer that many builds share.
  #
  # A layer is packed by a builder and never fetched from a cache. The
  # builds that mount a layer share its closure, so the builder has those
  # paths for them anyway, and packing the paths costs 2 to 3 s per GiB
  # where a substitute would download a second copy of the closure. Any
  # builder may pack it, a remote one included, so a remote builder that
  # runs the VM can pack the layer from the closure it holds.
  storeLayer =
    name: rootPaths:
    pkgs.runCommand name
      {
        allowSubstitutes = false;
        closure = pkgs.closureInfo { inherit rootPaths; };
      }
      ''
        ${lib.getExe rewind} layer --paths-from "$closure/store-paths" "$out"
      '';

  # The function route: `inRewind machine drv` is `drv` with a builder that
  # starts the VM inside Nix's sandbox and runs `drv`'s own builder there.
  # The result is an ordinary x86_64-linux derivation, which a stock
  # nix-daemon builds on a machine with the `kvm` and `rewind-<vendor>`
  # system features. Rewind is an input of the derivation, so the hash
  # covers the VM and its guest kernel too.
  inRewind =
    args: drv:
    let
      inherit (split args)
        machine
        layers
        nodes
        rewind
        ;

      # Every store path `drv` names, in one file, so the file's closure
      # is the closure `drv`'s builder may read. The paths that the peers
      # boot are in that closure too.
      inputs = pkgs.writeText "${drv.name}-inputs" (builtins.toJSON (drv.drvAttrs // nodesAttr nodes));
      closure = pkgs.closureInfo { rootPaths = [ inputs ]; };
    in
    assert lib.assertMsg (!(drv.drvAttrs ? outputHash)) ''
      inRewind: ${drv.name} is a fixed-output derivation, which Nix builds with the network, and a build in Rewind has none.
    '';
    lib.overrideDerivation drv (
      _:
      {
        # `drv`'s own builder and arguments become the job the VM runs.
        builder = pkgs.runtimeShell;
        args = [
          script
          (lib.getExe rewind)
          (lib.getExe pkgs.jq)
          "${closure}/store-paths"
          "${inputs}"
          drv.drvAttrs.builder
        ]
        ++ (drv.drvAttrs.args or [ ]);

        # A builder with KVM whose Nix says its CPU is this vendor's
        # (`programs.rewind.systemFeature` in the NixOS module). The VM gives
        # `drv`'s builder the uid-range sandbox, so the host needs no
        # uid-range of its own: `rewindSandbox` asks the VM for the sandbox.
        requiredSystemFeatures = hostFeatures drv ++ [
          "kvm"
          "rewind-${machine.vendor}"
        ];
        ${if uidRangeAsked drv then "rewindSandbox" else null} = uidRange;

        # The machine, and the vendor for `rewind build` to hold the builder
        # to, whatever its Nix says.
        rewindFlags = "${flagsOf machine} --vendor ${machine.vendor}";
        rewindRuntime = toString rewind;
      }
      // layersAttr layers
      // nodesAttr nodes
    );

  # The platform route: `onRewind machine drv` is `drv` asking for the
  # platform x86_64-rewind-<vendor> in place of x86_64-linux. Nix hands a
  # build for that platform to the program its external-builders setting
  # names, `rewind build --external-builder`, with no sandbox of its own
  # around the VM. `rewindRuntime` pins the Rewind package, including its
  # kernel and initrd. The configured external builder must match. A
  # derivation that asks for uid-range asks the VM for it in
  # `rewindSandbox` instead, as `inRewind`'s does; other derivations keep
  # their features as they are.
  onRewind =
    args: drv:
    let
      inherit (split args)
        machine
        layers
        nodes
        rewind
        ;
    in
    lib.overrideDerivation drv (
      _:
      {
        system = "x86_64-rewind-${machine.vendor}";
        rewindFlags = flagsOf machine;
        rewindRuntime = toString rewind;
        ${if uidRangeAsked drv then "requiredSystemFeatures" else null} = hostFeatures drv;
        ${if uidRangeAsked drv then "rewindSandbox" else null} = uidRange;
      }
      // layersAttr layers
      // nodesAttr nodes
    );
}
