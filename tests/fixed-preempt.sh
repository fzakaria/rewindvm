#!/usr/bin/env bash
# Run with nix develop -c bash tests/fixed-preempt.sh on a KVM host.
# Boot a job directly from the initramfs, without creating a recording.
set -euo pipefail

# The PMU must count correctly before a margin can address latency.
export FIXED_VENDOR
FIXED_VENDOR=$(awk '/^vendor_id/ { print $3; exit }' /proc/cpuinfo)
if [[ $FIXED_VENDOR == AuthenticAMD ]] &&
    ! cmp -s /proc/sys/kernel/random/boot_id /run/rewind/amd-branch-workaround; then
    echo "Check the AMD workaround with rewind pmu status first" >&2
    exit 1
fi

scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
mkdir "$scratch/rewind"

# Each trial boots the same archive independently. Pass probe names to
# run a subset, e.g. FIXED_SCHEDULE=3 nix develop -c bash tests/fixed-preempt.sh gc
if [[ $# == 0 ]]; then
    set -- preempt-flags preempt preempt-syscall preempt-fault preempt-fetch preempt-cold preempt-table preempt-signal awk gc http
fi
export FIXED_INITRD="$scratch/initrd"
for probe in "$@"; do
    echo "$probe"
    argv='["/probe"]'
    env_pairs='[]'
    unset FIXED_CONTROL FIXED_HTTP FIXED_FAULT FIXED_HANDOFF
    case "$probe" in
        preempt|preempt-flags|preempt-syscall|preempt-fault|preempt-fetch|preempt-cold|preempt-table|preempt-signal)
            fixture="tests/$probe.c"
            if [[ $probe == preempt-signal ]]; then
                export FIXED_CONTROL=1
            fi
            case "$probe" in
                preempt) export FIXED_HANDOFF=1 ;;
                preempt-fault|preempt-fetch|preempt-cold|preempt-table) export FIXED_FAULT=1 ;;
            esac
            flags=()
            if [[ $probe == preempt-table ]]; then
                fixture=tests/preempt-cold.c
                flags+=(-DCOLD_TABLE)
            fi
            if [[ $probe == preempt-syscall ]]; then
                fixture=tests/preempt-flags.c
                flags+=(-DPROBE_SYSCALL)
            fi
            nix shell nixpkgs#pkgsStatic.stdenv.cc -c x86_64-unknown-linux-musl-cc \
                -static -pthread -O2 -mno-red-zone "${flags[@]}" "$fixture" -o "$scratch/probe"
            ;;
        awk)
            busybox=$(nix build --no-link --print-out-paths nixpkgs#pkgsStatic.busybox)
            install -m755 "$busybox/bin/busybox" "$scratch/probe"
            argv='["awk","BEGIN { for(i=0;i<250000;i++) s+=i; print s }"]'
            # The finite loop can reach another exit without a timer.
            export FIXED_CONTROL=1
            ;;
        gc)
            CGO_ENABLED=0 nix shell nixpkgs#go -c go build -trimpath \
                -o "$scratch/probe" tests/preempt-gc.go
            ;;
        http)
            # The Go standard library test hung with exit-only scheduling.
            CGO_ENABLED=0 nix shell nixpkgs#go -c go test -c -trimpath \
                -o "$scratch/probe" net/http
            argv='["/probe","-test.v","-test.run=^TestServerKeepAlivesEnabled$/^h2$"]'
            env_pairs='[["GOMAXPROCS","4"]]'
            export FIXED_HTTP=1
            ;;
        *)
            echo "unknown probe $probe" >&2
            exit 1
            ;;
    esac

    cat >"$scratch/rewind/job.json" <<JOB
{
    "argv": $argv, "program": "/probe", "env": $env_pairs, "cwd": "/", "uid": 0, "gid": 0,
    "hostname": "localhost", "root": "initramfs", "files": [],
    "outputs": [], "output": "plain", "sandbox": "shared", "layers": 0
}
JOB

    # Hold the archive timestamps fixed across separate invocations.
    touch -d @1 "$scratch"/{rewind,rewind/job.json,probe}
    cp "$REWIND_INITRD" "$FIXED_INITRD"
    chmod u+w "$FIXED_INITRD"
    (cd "$scratch" && printf '%s\n' rewind rewind/job.json probe |
        cpio --quiet --reproducible --owner=0:0 -o -H newc >> "$FIXED_INITRD")
    timeout 180 cargo test -p rewind-vmm fixed_preemption -- --ignored --nocapture
done
