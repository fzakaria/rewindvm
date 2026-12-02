#!/bin/sh
set -eu
test -b /dev/vda
printf 'disk-fault-baseline\n' | dd of=/dev/vda bs=4096 count=1 conv=sync 2>/dev/null
sync
echo READY_FOR_EIO
read -r _ < /dev/hvc0
echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
if dd if=/dev/vda of=/dev/null bs=4096 count=1 iflag=direct 2>/dev/null; then
    echo EIO_MISSED
    exit 1
fi
echo EIO_OBSERVED
read -r _ < /dev/hvc0
echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
dd if=/dev/vda of=/tmp/readback bs=4096 count=1 iflag=direct 2>/dev/null
READBACK=$(head -n 1 /tmp/readback)
echo "CLEAR_READBACK=$READBACK"
test "$READBACK" = "disk-fault-baseline"
echo DISK_FAULTS_REPLAY_OK
