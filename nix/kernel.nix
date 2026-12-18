# `nix build .#kernel`: the guest kernel. Upstream Linux from nixpkgs, with
# the Rewind platform patches and a config of our own:
#   - x86_64: `guest/linux/config` merged over `x86_64_defconfig` (boots `vmlinux`)
#   - aarch64: `guest/linux/config-arm64` merged over `allnoconfig` with the
#     ARM64 Rewind platform (`guest/linux/arm64/rewind.c`, boots `Image` and
#     ships `vmlinux` alongside it for `rewind gdb`)
#
# A plain derivation rather than nixpkgs' kernel builder: that builder is
# shaped around distribution configs with thousands of modules, and this
# kernel has no modules at all.
#
# Two outputs of one build, so they describe the same code. `out` is what
# runs and `rewind gdb` start from: `vmlinux` (and `Image` on aarch64),
# `System.map`, `.config` and the kernel's gdb scripts (`lx-ps`, `lx-dmesg`
# and the rest). `debug` is nixpkgs' separateDebugInfo output: `vmlinux`'s
# DWARF under `lib/debug/.build-id`, which gdb and debuginfod servers such as
# nixseparatedebuginfod2 find by build ID, with links to the source and
# the files the Rewind patch changes. Runs depend on `out` only, so the
# DWARF is fetched only by someone who debugs.
#
# `extraConfig` is a Kconfig fragment merged after the base config. It
# cannot change a symbol that the base config sets, since the configure
# phase fails on any line of the two that does not come out as written.
# `withConfig` gives the kernel with another fragment.
{
  pkgs,
  extraConfig ? "",
}:
let
  inherit (pkgs) lib;
  isAarch64 = pkgs.stdenv.hostPlatform.isAarch64;

  # On macOS Apple Silicon (`aarch64-darwin`), build the guest Linux kernel
  # via the aarch64-linux cross package set.
  kernelPkgs =
    if pkgs.stdenv.hostPlatform.isLinux then pkgs else pkgs.pkgsCross.aarch64-multiplatform;

  baseConfig = if isAarch64 then ../guest/linux/config-arm64 else ../guest/linux/config;

  # The fragment ends with a newline, so that the check of the configure
  # phase reads its last line too.
  fragments = [
    baseConfig
  ]
  ++ lib.optional (extraConfig != "") (
    pkgs.writeText "rewind-extra-config" (
      if lib.hasSuffix "\n" extraConfig then extraConfig else extraConfig + "\n"
    )
  );

  # A named series rather than linux_latest, so updating nixpkgs never
  # moves the guest to a new major version without the patch being ported.
  upstream = kernelPkgs.linux_7_2;

  # Arch-independent kernel patches shared by both x86_64 and ARM64.
  sharedPatches = [
    ../guest/linux/rewind-guest.patch
    # rewind.dirents=N: directories listed in the order of a SipHash of
    # each name keyed by N, as an ext4 made with another hash seed would
    ../guest/linux/rewind-dirents.patch
    # A record, and so an exit, at every context switch, and the
    # scheduler's hrtick off, which read the clock at every switch
    ../guest/linux/rewind-switch.patch
    # The trace events' formats left as compiled, rather than rewritten
    # for tracefs readers in a boot step that took more than half of a
    # short run's guest time
    ../guest/linux/rewind-trace.patch
    # For rewind time: why the thread that left the CPU left it, and a
    # wake record for every wakeup, in the buffer the monitor drains
    ../guest/linux/rewind-time.patch
    # rewind.cpus=N in /proc/cpuinfo and sysfs's online, possible,
    # present and enabled lists, so every proc and sysfs a job mounts
    # says N, in any user namespace
    ../guest/linux/rewind-cpus.patch
  ];

  x86Patches = [
    ../guest/linux/rewind-x86.patch
    # x87 and SSE marked in use in the init state and in every save, so
    # every kind of core saves the same bytes
    ../guest/linux/rewind-xstate.patch
    # A TLB flush where a write fault makes a page writable, so every kind
    # of core takes the same page faults
    ../guest/linux/rewind-tlb.patch
    # Deterministic L1 x86_64 KVM (RDTSC/RDTSCP trapping on SVM and VMX,
    # virtual 1 GHz TSC, hrtimer-only LAPIC timers, zero halt polling)
    ../guest/linux/rewind-x86-nested-kvm.patch
  ];

  arm64Patches = [
    ../guest/linux/rewind-arm64.patch
    # Deterministic L1 ARM64 KVM (stage-2 exec binary rewriter, timer routing,
    # and synthetic ICH_LR0_EL2 delivery for no-vGIC L2 guests)
    ../guest/linux/rewind-arm64-nested-kvm.patch
  ];

  appliedPatches = sharedPatches ++ (if isAarch64 then arm64Patches else x86Patches);

  # Only the guest/linux/ subtree is needed to copy Rewind's standalone C
  # sources, keeping the derivation hash independent of Rust edits.
  guestLinuxSrc = lib.fileset.toSource {
    root = ../.;
    fileset = ../guest/linux;
  };
in
kernelPkgs.stdenv.mkDerivation {
  pname = "rewind-guest-kernel";
  separateDebugInfo = true;
  inherit (upstream) version src;
  patches = appliedPatches;

  depsBuildBuild = [ kernelPkgs.buildPackages.stdenv.cc ];
  nativeBuildInputs = [
    kernelPkgs.buildPackages.bison
    kernelPkgs.buildPackages.flex
    kernelPkgs.buildPackages.perl
    kernelPkgs.buildPackages.bc
    kernelPkgs.buildPackages.openssl
    kernelPkgs.buildPackages.elfutils
    kernelPkgs.buildPackages.zstd
    kernelPkgs.buildPackages.python3
    kernelPkgs.buildPackages.hexdump
  ];

  # The kernel's own Makefiles hardcode /bin/pwd and friends.
  postPatch = ''
    ${if isAarch64 then ''
      cp ${guestLinuxSrc}/guest/linux/arm64/hypervisor.h arch/arm64/include/asm/rewind.h
      cp ${guestLinuxSrc}/guest/linux/rewind_common.h arch/arm64/kernel/rewind_common.h
      cp ${guestLinuxSrc}/guest/linux/rewind_common.c arch/arm64/kernel/rewind_common.c
      cp ${guestLinuxSrc}/guest/linux/arm64/rewind.c arch/arm64/kernel/rewind.c
    '' else ''
      cp ${guestLinuxSrc}/guest/linux/rewind_common.h arch/x86/kernel/cpu/rewind_common.h
      cp ${guestLinuxSrc}/guest/linux/rewind_common.c arch/x86/kernel/cpu/rewind_common.c
      cp ${guestLinuxSrc}/guest/linux/x86/rewind.c arch/x86/kernel/cpu/rewind.c
    ''}
    patchShebangs scripts
  '';

  # A fixed build identity, so the kernel's version banner does not change
  # between otherwise identical builds.
  #
  # The last two keep the derivation's output path out of the build.
  # The path changes with any change to this file's text, a comment
  # included, and a run's id hashes vmlinux, so every run's id moved
  # with such a change. stdenv has the linker add `$out/lib` to the run
  # path of what it links, and the kernel links its vDSO images as
  # shared objects and keeps them inside vmlinux: NIX_NO_SELF_RPATH
  # leaves the run path out, and the kernel loads no library through
  # one. stdenv also seeds the compiler's random names with the start of
  # the output path's hash, and GCC writes the flag into the DWARF,
  # which the build IDs of the vDSOs and of vmlinux are hashes of:
  # NIX_OUTPATH_USED_AS_RANDOM_SEED gives the seed a fixed name instead.
  env = {
    KBUILD_BUILD_USER = "rewind";
    KBUILD_BUILD_HOST = "rewind";
    KBUILD_BUILD_TIMESTAMP = "1970-01-01";
    NIX_NO_SELF_RPATH = "1";
    NIX_OUTPATH_USED_AS_RANDOM_SEED = "rewind-guest-kernel";

    # zstd compiles some functions with `target("bmi2")`. In such a
    # function, GCC reads the stack protector canary at `%gs:0x28`, not at
    # the global `__stack_chk_guard` that a kernel without SMP uses. The GS
    # base of the guest is 0, so each call of such a function causes an
    # oops. `DYNAMIC_BMI2=0` removes these functions.
    #
    # The cause is GCC PR target/128960: a function with a `target`
    # attribute loses `-mstack-protector-guard=global`. GCC 16.2.0 has
    # the bug. The gcc-14, gcc-15 and gcc-16 branches carry the fix since
    # 2026-12-03, so the releases after 16.2 will have it, and the flag
    # can go once the kernel is built with one of them. If the flag goes
    # too early, checks.kernel-stack-guard fails.
    KCFLAGS = "-DDYNAMIC_BMI2=0";
  };

  makeFlags = lib.optionals (
    isAarch64 && kernelPkgs.stdenv.buildPlatform != kernelPkgs.stdenv.hostPlatform
  ) [
    "ARCH=arm64"
    "CROSS_COMPILE=${kernelPkgs.stdenv.cc.targetPrefix}"
  ];

  configurePhase = ''
    runHook preConfigure
    ${if isAarch64 then ''
      make $makeFlags allnoconfig
      scripts/kconfig/merge_config.sh -m .config ${lib.escapeShellArgs fragments}
      make $makeFlags olddefconfig

      grep -qxF "CONFIG_REWIND_GUEST=y" .config
      grep -qxF "CONFIG_OF_PMEM=y" .config
      grep -qxF "CONFIG_EVENT_TRACING=y" .config
    '' else ''
      make x86_64_defconfig
      scripts/kconfig/merge_config.sh -m .config ${lib.escapeShellArgs fragments}
      make olddefconfig
    ''}

    # merge_config warns and carries on when a symbol does not take. Here
    # that would mean a kernel that boots somewhere else than intended, so
    # every symbol the fragments set must come out exactly as written.
    # merge_config also skips a line it cannot read, such as an indented
    # one, so such a line fails too rather than set nothing.
    failed=0
    while IFS= read -r line; do
      case "$line" in
        CONFIG_*=*)
          grep -qxF "$line" .config || { echo "config did not take: $line"; failed=1; } ;;
        "# CONFIG_"*" is not set")
          sym=''${line#\# }; sym=''${sym%% *}
          if grep -q "^$sym=" .config; then echo "config did not take: $line"; failed=1; fi ;;
        "" | "#"*) ;;
        *)
          echo "not a Kconfig line: $line"; failed=1 ;;
      esac
    done < <(cat ${lib.escapeShellArgs fragments})
    [ "$failed" = 0 ]
    runHook postConfigure
  '';

  buildPhase = ''
    runHook preBuild

    # No flag the compiler and linker wrappers add may name an output
    # path (see `env` above). The seed stdenv gives the compiler is the
    # first ten characters of the path's last part, the start of its
    # hash, so those are what to look for.
    for output in $outputs; do
      path=''${!output}
      name=''${path##*/}
      if env | grep -E '^NIX_[A-Za-z0-9_]*FLAGS' | grep -F "''${name:0:10}"; then
        echo "a flag of the compiler's or the linker's wrapper names the output $output" >&2
        exit 1
      fi
    done

    ${if isAarch64 then ''
      make $makeFlags -j$NIX_BUILD_CORES Image vmlinux scripts_gdb
    '' else ''
      make -j$NIX_BUILD_CORES vmlinux scripts_gdb
    ''}
    runHook postBuild
  '';

  # vmlinux goes in whole: the separateDebugInfo hook moves its DWARF to
  # `debug` in the fixup phase, and the strip after it, told about
  # vmlinux here, leaves the symbol table.
  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp .config System.map vmlinux $out/
    ${lib.optionalString isAarch64 ''
      cp arch/arm64/boot/Image $out/Image
    ''}
    # The gdb scripts are the Python files in scripts/gdb, some of them
    # generated, next to the build's own files there.
    (cd scripts/gdb && find . -name '*.py' -exec install -D -m 444 {} $out/scripts/gdb/{} \;)
    cp -L vmlinux-gdb.py $out/vmlinux-gdb.py
    runHook postInstall
  '';
  stripDebugList = [ "vmlinux" ];

  # The hook's source overlay holds the files that differ from the
  # tarball, for gdb to show as built.
  postFixup = ''
    # vmlinux must be the same bytes whatever this derivation's output
    # path and build directory are, so that only a change to the kernel
    # moves a run's id. vmlinux, the vDSO images inside it included,
    # names no store path and nothing under the build directory.
    for path in "$NIX_STORE/" "$NIX_BUILD_TOP/"; do
      if grep -a -q -F "$path" $out/vmlinux; then
        echo "vmlinux holds a path under $path:" >&2
        strings -a $out/vmlinux | grep -F "$path" >&2
        exit 1
      fi
    done

    overlay=$debug/src/overlay/$sourceRoot
    rm -rf "$overlay"
    ${if isAarch64 then ''
      for file in \
        arch/arm64/include/asm/rewind.h \
        arch/arm64/kernel/rewind.c \
        arch/arm64/kernel/rewind_common.c \
        arch/arm64/kernel/rewind_common.h; do
        install -D -m 444 "$file" "$overlay/$file"
      done
    '' else ''
      for file in \
        arch/x86/kernel/cpu/rewind.c \
        arch/x86/kernel/cpu/rewind_common.c \
        arch/x86/kernel/cpu/rewind_common.h; do
        install -D -m 444 "$file" "$overlay/$file"
      done
    ''}
    sed -n 's|^+++ b/||p' ${
      lib.concatMapStringsSep " " (patch: "${patch}") appliedPatches
    } | cut -f1 | sort -u |
      while read -r file; do
        install -D -m 444 "$file" "$overlay/$file"
      done
  '';

  passthru = {
    bootImage = if isAarch64 then "Image" else "vmlinux";
    withConfig =
      extraConfig:
      import ./kernel.nix {
        inherit pkgs extraConfig;
      };
  };

  meta = {
    description = "Linux for the Rewind VM guest";
    license = lib.licenses.gpl2Only;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
}
