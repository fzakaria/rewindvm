#!/bin/sh
set -eu

# L2 cluster driver node (a): exercises all VirtIO devices inside nested KVM.
test -b /dev/vda
test -c /dev/hvc0
test -c /dev/rewind-console
test -c /dev/hwrng
test -f /dev/rewind-cov

printf 'l2-virtio-blk-ok' | dd of=/dev/vda bs=4096 count=1 conv=sync,fsync 2>/dev/null
BLK_READ=$(dd if=/dev/vda bs=512 count=1 2>/dev/null | tr -d '\0' || true)
test "$BLK_READ" = "l2-virtio-blk-ok"

RNG_HEX=$(dd if=/dev/hwrng bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
test "${#RNG_HEX}" -eq 64
test "$RNG_HEX" != "0000000000000000000000000000000000000000000000000000000000000000"

ping -c 1 -W 2 10.0.1.2 >/dev/null

printf 'L2_CLUSTER_TX_OK\n' > /dev/rewind-console
echo "L2_CLUSTER_RNG_HEX=$RNG_HEX"
echo "L2_CLUSTER_NODE_A_OK"
