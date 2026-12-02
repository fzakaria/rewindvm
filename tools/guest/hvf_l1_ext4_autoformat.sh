#!/bin/sh
set -eu
test -c /dev/sysgenid
test -c /dev/userfaultfd
if [ ! -f /data/probe.txt ]; then
    echo ext4-ok > /data/probe.txt
    sync
    echo READY_FOR_DISK_EIO
    read -r _ < /dev/hvc0
    echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
    if dd if=/dev/vda of=/dev/null bs=4096 count=1 iflag=direct 2>/dev/null; then
        echo DISK_EIO_MISSED
        exit 1
    fi
    echo DISK_EIO_OBSERVED
    read -r _ < /dev/hvc0
    echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
    dd if=/dev/vda of=/dev/null bs=4096 count=1 iflag=direct 2>/dev/null
    echo READY_FOR_EXT4_CRASH
    sleep 60
else
    echo "POST_CRASH_EXT4=$(cat /data/probe.txt)"
fi
