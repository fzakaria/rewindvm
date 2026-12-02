#!/bin/sh
set -eu
test -c /dev/sysgenid
if [ ! -f /data/probe.txt ]; then
    echo ext4-ok > /data/probe.txt
    sync
    echo READY_FOR_EXT4_CRASH
    sleep 60
else
    echo "POST_CRASH_EXT4=$(cat /data/probe.txt)"
fi
