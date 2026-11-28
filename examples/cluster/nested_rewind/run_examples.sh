#!/bin/sh
set -eu

export HOME=/tmp
export TMPDIR=/tmp
export REWIND_STORE=/tmp/rewind-store
export REWIND_KERNEL=/opt/rewind/Image
export REWIND_INITRD=/opt/rewind/initrd
mkdir -p "$REWIND_STORE"

run_one() {
    name="$1"
    shift
    echo "=== [nested-rewind] $name ==="
    out=$(/usr/local/bin/rewind run \
        --root /opt/rewind/examples.erofs \
        --mem 128 \
        --epoch 1700000000 \
        --seed 42 \
        --clock exits \
        --cpu host \
        --json \
        -- "$@")
    echo "$out"
    echo "--- [nested-rewind] replay $name (--machine every) ---"
    rep=$(/usr/local/bin/rewind replay @ --machine every --json)
    echo "$rep"
    echo "$rep" | grep -q '"identical":true'
    rm -rf "$HOME/.local/share/rewind/runs"
}

run_one stamp /usr/local/bin/stamp
run_one bank /usr/local/bin/bank
run_one counter /usr/local/bin/counter
run_one philosophers /usr/local/bin/philosophers
run_one waiter /usr/local/bin/waiter
run_one config /usr/local/bin/config
run_one test_pool_basic /usr/local/bin/test_pool_basic
run_one test_pool_shutdown /usr/local/bin/test_pool_shutdown

echo "NESTED_REWIND_ALL_OK"
