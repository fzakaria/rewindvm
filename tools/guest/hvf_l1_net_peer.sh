#!/bin/sh
set -eu

# Peer node on L1 cluster for verifying virtio-net alongside nested_kvm.
test -c /dev/hvc0
test -c /dev/hwrng
test -f /dev/rewind-cov
echo "L1_PEER_READY"
sleep 120
