#!/bin/sh
set -eu

# 1. Verify virtio-blk (/dev/vda + /dev/rwd0 compat symlink)
test -b /dev/vda
test -L /dev/rwd0
BLK_SIZE=$(cat /sys/block/vda/size)
BLK_SERIAL=$(cat /sys/block/vda/serial 2>/dev/null || echo "")
echo "VIRTIO_BLK_SIZE=$BLK_SIZE"
echo "VIRTIO_BLK_SERIAL=$BLK_SERIAL"
test "$BLK_SIZE" = "32768"

# Boot 2 after power-loss crash: check durable sector 0 vs unflushed sector 8.
MARKER=$(dd if=/dev/vda bs=512 count=1 2>/dev/null | tr -d '\0' || true)
if [ "$MARKER" = "durable-virtio-blk" ]; then
    echo "POST_CRASH_PERSISTED=$MARKER"
    VOLATILE=$(dd if=/dev/vda bs=4096 skip=1 count=1 2>/dev/null | tr -d '\0' || true)
    if [ -z "$VOLATILE" ]; then
        echo "POST_CRASH_UNFLUSHED=dropped"
    else
        echo "POST_CRASH_UNFLUSHED=$VOLATILE"
    fi
    exit 0
fi

# 2. Verify virtio-rng (/dev/hwrng) returns 32 non-zero deterministic bytes.
test -c /dev/hwrng
RNG_HEX=$(dd if=/dev/hwrng bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')
echo "VIRTIO_RNG_HEX=$RNG_HEX"
if [ "${#RNG_HEX}" -ne 64 ] || [ "$RNG_HEX" = "0000000000000000000000000000000000000000000000000000000000000000" ]; then
    echo "FAIL: invalid /dev/hwrng output: $RNG_HEX" >&2
    exit 1
fi

# 3. Verify virtio-console (/dev/hvc0 bind-mounted at /dev/rewind-console).
test -c /dev/hvc0
test -c /dev/rewind-console
printf 'durable-virtio-blk' | dd of=/dev/vda bs=4096 count=1 conv=sync,fsync 2>/dev/null
echo "READY_FOR_CONSOLE"

LINE=""
IFS= read -r LINE < /dev/rewind-console
echo "CONSOLE_RX=$LINE"
if [ "$LINE" != "PING-VIRTIO-CONSOLE" ]; then
    echo "FAIL: unexpected console input: $LINE" >&2
    exit 1
fi
printf 'PONG-VIRTIO-CONSOLE\n' > /dev/rewind-console

# Write an unflushed block directly to /dev/vda (oflag=direct bypasses guest page
# cache so sectors land in VirtioBlk's volatile write cache without FLUSH) and wait
# for host crash + restart.
printf 'volatile-write' | dd of=/dev/vda bs=4096 seek=1 count=1 conv=sync oflag=direct 2>/dev/null
echo "READY_FOR_CRASH"
sleep 30
