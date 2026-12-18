# `nix build .#kernel`: the guest kernel. Upstream Linux from nixpkgs, with
# the Rewind platform patch (guest/linux/rewind-guest.patch) and a config of
# our own (guest/linux/config) merged over x86_64_defconfig.
#
# A plain derivation rather than nixpkgs' kernel builder: that builder is
# shaped around distribution configs with thousands of modules, and this
# kernel has no modules at all.
#
# Two outputs of one build, so they describe the same code. `out` is what
# runs and `rewind gdb` start from: vmlinux, which the VM boots and gdb
# reads the symbol table of, with no DWARF, System.map, the final .config and the
# kernel's gdb scripts (lx-ps, lx-dmesg and the rest). `debug` is
# nixpkgs' separateDebugInfo output: vmlinux's DWARF under
# lib/debug/.build-id, which gdb and debuginfod servers such as
# nixseparatedebuginfod2 find by build ID, with links to the source and
# the files the Rewind patch changes. Runs depend on `out` only, so the
# DWARF is fetched only by someone who debugs.
#
# `extraConfig` is a Kconfig fragment merged after guest/linux/config. It
# cannot change a symbol that guest/linux/config sets, since the configure
# phase fails on any line of the two that does not come out as written.
# `withConfig` gives the kernel with another fragment.
{
  pkgs,
  extraConfig ? "",
}:
let
  inherit (pkgs) lib;

  # The fragment ends with a newline, so that the check of the configure
  # phase reads its last line too.
  fragments = [
    ../guest/linux/config
  ]
  ++ lib.optional (extraConfig != "") (
    pkgs.writeText "rewind-extra-config" (
      if lib.hasSuffix "\n" extraConfig then extraConfig else extraConfig + "\n"
    )
  );

  # A named series rather than linux_latest, so updating nixpkgs never
  # moves the guest to a new major version without the patch being ported.
  upstream = pkgs.linux_7_2;

  patches = [
    ../guest/linux/rewind-guest.patch
    # rewind.dirents=N: directories listed in the order of a SipHash of
    # each name keyed by N, as an ext4 made with another hash seed would
    ../guest/linux/rewind-dirents.patch
    # Read and write records, appended to a buffer the monitor drains at
    # steps it takes anyway
    ../guest/linux/rewind-io.patch
    # x87 and SSE marked in use in the init state and in every save, so
    # every kind of core saves the same bytes
    ../guest/linux/rewind-xstate.patch
    # A TLB flush where a write fault makes a page writable, so every kind
    # of core takes the same page faults
    ../guest/linux/rewind-tlb.patch
    # A record, and so an exit, at every context switch, and the
    # scheduler's hrtick off, which read the clock at every switch
    ../guest/linux/rewind-switch.patch
    # The trace events' formats left as compiled, rather than rewritten
    # for tracefs readers in a boot step that took more than half of a
    # short run's guest time
    ../guest/linux/rewind-trace.patch
    # The file events' path lock taken only by the system calls that
    # report a file event, not by every one that returns
    ../guest/linux/rewind-path-lock.patch
    # For rewind time: why the thread that left the CPU left it, and a
    # wake record for every wakeup, in the buffer the monitor drains
    ../guest/linux/rewind-time.patch
    # rewind.cpus=N in /proc/cpuinfo and sysfs's online, possible,
    # present and enabled lists, so every proc and sysfs a job mounts
    # says N, in any user namespace
    ../guest/linux/rewind-cpus.patch
    # a network device for each NIC the monitor gives the machine, on
    # the paravirtual network of a run with more than one machine
    ../guest/linux/rewind-net.patch
  ];
in
pkgs.stdenv.mkDerivation {
  pname = "rewind-guest-kernel";
  separateDebugInfo = true;
  inherit (upstream) version src;
  inherit patches;

  depsBuildBuild = [ pkgs.buildPackages.stdenv.cc ];
  nativeBuildInputs = [
    pkgs.bison
    pkgs.flex
    pkgs.perl
    pkgs.bc
    pkgs.openssl
    pkgs.elfutils
    pkgs.zstd
    pkgs.python3
    pkgs.hexdump
  ];

  # The kernel's own Makefiles hardcode /bin/pwd and friends.
  postPatch = ''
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

  configurePhase = ''
    runHook preConfigure
    make x86_64_defconfig
    scripts/kconfig/merge_config.sh -m .config ${lib.escapeShellArgs fragments}
    make olddefconfig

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

    make -j$NIX_BUILD_CORES vmlinux scripts_gdb
    runHook postBuild
  '';

  # vmlinux goes in whole: the separateDebugInfo hook moves its DWARF to
  # `debug` in the fixup phase, and the strip after it, told about
  # vmlinux here, leaves the symbol table.
  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp .config System.map vmlinux $out/
    # The gdb scripts are the Python files in scripts/gdb, some of them
    # generated, next to the build's own files there.
    (cd scripts/gdb && find . -name '*.py' -exec install -D -m 444 {} $out/scripts/gdb/{} \;)
    cp -L vmlinux-gdb.py $out/vmlinux-gdb.py
    runHook postInstall
  '';
  stripDebugList = [ "vmlinux" ];

  # The hook's source overlay holds the files that differ from the
  # tarball, for gdb to show as built. It finds them by checksum, so it
  # misses the files the patches add, rewind.c among them, and takes in
  # the scripts patchShebangs changed, which would make `debug` depend on
  # perl and python. The overlay is made the patches' files instead.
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
    sed -n 's|^+++ b/||p' ${
      lib.concatMapStringsSep " " (patch: "${patch}") patches
    } | cut -f1 | sort -u |
      while read -r file; do
        install -D -m 444 "$file" "$overlay/$file"
      done
  '';

  passthru.withConfig =
    extraConfig:
    import ./kernel.nix {
      inherit pkgs extraConfig;
    };

  meta = {
    description = "Linux for the Rewind VM guest";
    license = lib.licenses.gpl2Only;
    platforms = [ "x86_64-linux" ];
  };
}
