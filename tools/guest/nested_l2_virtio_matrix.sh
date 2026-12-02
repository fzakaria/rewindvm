#!/bin/sh
set -eu

export PATH=/rewind/tools/bin:/bin:/usr/bin
export HOME=/tmp
export TMPDIR=/tmp
export REWIND_HOME=/tmp/l2-rewind-home
mkdir -p "$REWIND_HOME" /opt/nested

# 1. Verify L1's own VirtIO devices work normally alongside nested_kvm=true.
test -c /dev/kvm
test -b /dev/vda
test -c /dev/hvc0
test -c /dev/rewind-console
test -c /dev/hwrng
test -f /dev/rewind-cov

L1_RNG=$(dd if=/dev/hwrng bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
test "${#L1_RNG}" -eq 64
ping -c 1 -W 2 10.0.0.2 >/dev/null
echo "L1_NESTED_DEVICES_OK"

# Unpack static Linux aarch64 rewind, ARM64 Image, initrd, and busybox.erofs from /dev/vda.
tar -xf /dev/vda -C /opt/nested
chmod +x /opt/nested/rewind
export REWIND_KERNEL=/opt/nested/Image
export REWIND_INITRD=/opt/nested/initrd

# 2. Verify L2 standalone rewind run (virtio_devices=true -> nested KVM vGICv3
#    + virtio-console + virtio-rng + virtio-vsock), replay, cat, files, and shell.
echo "=== [L2] standalone virtio-console + virtio-rng + vGICv3 ==="
/opt/nested/rewind run \
    --root /opt/nested/busybox.erofs \
    --mem 128 \
    --epoch 1700000000 \
    --seed 42 \
    --clock exits \
    --cpu host \
    --name l2-standalone \
    -- /bin/sh -c 'set -eu; test -c /dev/hvc0; test -c /dev/hwrng; printf "hello-l2-standalone\n" > /tmp/l2.txt; echo L2_STANDALONE_RUN_OK'

L2_RUN_ID=""
for d in "$REWIND_HOME/runs"/*; do
    L2_RUN_ID=$(basename "$d")
    break
done
test -n "$L2_RUN_ID"
grep -q '"virtio_devices": true' "$REWIND_HOME/runs/$L2_RUN_ID/manifest.json"

/opt/nested/rewind replay "$L2_RUN_ID" --machine every
L2_STEPS=$(sed -n 's/.*"step":[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$REWIND_HOME/runs/$L2_RUN_ID/manifest.json")
L2_STEPS=${L2_STEPS%%
*}
test -n "$L2_STEPS"
test "$(/opt/nested/rewind cat "$L2_RUN_ID" "$L2_STEPS" /tmp/l2.txt)" = "hello-l2-standalone"
L2_FILES=$(/opt/nested/rewind files "$L2_RUN_ID" "$L2_STEPS" /tmp)
case "$L2_FILES" in
    *l2.txt*) ;;
    *) echo "FAIL: missing l2.txt in files output: $L2_FILES" >&2; exit 1 ;;
esac
L2_SHELL=$(printf 'cat /tmp/l2.txt\necho L2_SHELL_OK\nexit\n' | /opt/nested/rewind shell "$L2_RUN_ID" "$L2_STEPS")
case "$L2_SHELL" in
    *hello-l2-standalone*) ;;
    *) echo "FAIL: missing hello-l2-standalone in shell output: $L2_SHELL" >&2; exit 1 ;;
esac
case "$L2_SHELL" in
    *L2_SHELL_OK*) ;;
    *) echo "FAIL: missing L2_SHELL_OK in shell output: $L2_SHELL" >&2; exit 1 ;;
esac
echo "L2_STANDALONE_ALL_OK"

# Clean standalone runs to keep /tmp tmpfs lean before L2 cluster run.
rm -rf "$REWIND_HOME/runs"

# 3. Verify L2 2-node cluster (virtio-blk, virtio-console, virtio-rng,
#    virtio-net, virtio-fs) and L2 cluster replay --machine every.
echo "=== [L2] 2-node cluster VirtIO matrix ==="
/opt/nested/rewind cluster run /tmp/l2_cluster.json \
    --seed 42 \
    --epoch 1700000000 \
    --cpu host \
    --clock exits
L2_CLUSTER_ID=""
for d in "$REWIND_HOME/clusters"/*; do
    L2_CLUSTER_ID=$(basename "$d")
    break
done
test -n "$L2_CLUSTER_ID"
/opt/nested/rewind cluster replay "$L2_CLUSTER_ID" --machine every
echo "L2_CLUSTER_ALL_OK"

echo "NESTED_L2_VIRTIO_MATRIX_OK"
