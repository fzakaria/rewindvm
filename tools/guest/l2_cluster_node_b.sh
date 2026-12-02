#!/bin/sh
set -eu

# L2 cluster peer node (b): verifies basic VirtIO devices and answers pings.
test -c /dev/hvc0
test -c /dev/hwrng
test -f /dev/rewind-cov
echo "L2_CLUSTER_NODE_B_READY"
sleep 60
