#!/usr/bin/env bash
# Runs a sync_wal writer on a disposable ext4 image and makes the storage fail under it.
#
#   sudo scripts/storage_faults_linux.sh enospc [rounds]   the filesystem runs out of space
#   sudo scripts/storage_faults_linux.sh flakey [rounds]   dm-flakey fails every write, then
#                                                          the image is remounted
#
# `flakey` needs dmsetup and a kernel with dm-flakey. The script only mounts the image it
# creates in its own mktemp directory. Run it on a disposable machine, not in hosted CI.
set -euo pipefail

mode=${1:-}
rounds=${2:-5}
case $mode in enospc | flakey) ;; *) sed -n '2,11p' "$0"; exit 2 ;; esac
[ "$(id -u)" = 0 ] || { echo "needs root for losetup and mount" >&2; exit 2; }
if [ "$mode" = flakey ]; then
    command -v dmsetup >/dev/null || { echo "dmsetup not found" >&2; exit 2; }
    modprobe dm-flakey 2>/dev/null || true
    dmsetup targets | grep -q '^flakey' || { echo "kernel has no dm-flakey target" >&2; exit 2; }
fi

cd "$(dirname "$0")/.."
test_bin=${SQUISHDB_CRASH_KILL_BIN:-$(cargo test --release --test crash_kill --no-run 2>&1 |
    sed -n 's/.*(\(.*crash_kill-[0-9a-f]*\)).*/\1/p')}
[ -x "$test_bin" ] || { echo "could not build tests/crash_kill.rs" >&2; exit 1; }

work=$(mktemp -d)
mnt=$work/mnt
dm=squishdb-fault-$$
loop=
writer=
mkdir "$mnt"

release() {
    if [ -n "$writer" ]; then kill -9 "$writer" 2>/dev/null || true; wait "$writer" 2>/dev/null || true; writer=; fi
    if mountpoint -q "$mnt"; then umount "$mnt"; fi
    if [ "$mode" = flakey ] && dmsetup info "$dm" >/dev/null 2>&1; then dmsetup remove --retry "$dm"; fi
    if [ -n "$loop" ]; then losetup -d "$loop"; loop=; fi
}
cleanup() {
    release
    rm -rf -- "$work"
}
trap cleanup EXIT

run_test() {
    SQUISHDB_STORAGE_FAULT_DB=$mnt/crash.sqdb SQUISHDB_STORAGE_FAULT_ACK=$work/ack.log \
        "$test_bin" --exact "$1" --ignored --nocapture
}

start_writer() {
    SQUISHDB_CRASH_CHILD=$mnt/crash.sqdb SQUISHDB_CRASH_ACK=$work/ack.log SQUISHDB_CRASH_WRITER=0 \
        SQUISHDB_CRASH_MVCC=0 SQUISHDB_CRASH_SYNC=1 \
        "$test_bin" --exact crash_child_entry --nocapture >"$work/writer.log" 2>&1 &
    writer=$!
}

for round in $(seq "$rounds"); do
    rm -f "$work/ack.log" "$work/disk.img"
    truncate -s 32M "$work/disk.img"
    mkfs.ext4 -q -m 0 "$work/disk.img"
    loop=$(losetup --find --show "$work/disk.img")
    if [ "$mode" = enospc ]; then
        mount "$loop" "$mnt"
        run_test storage_fault_setup >/dev/null 2>&1
        # Leave a different amount of space in each round so different writes hit the limit.
        free=$(df --output=avail -k "$mnt" | tail -1)
        dd if=/dev/zero of="$mnt/ballast" bs=1K count=$((free - 48 - round * 13 % 80)) status=none
        start_writer
        for _ in $(seq 300); do kill -0 "$writer" 2>/dev/null || break; sleep 0.1; done
        if kill -0 "$writer" 2>/dev/null; then echo "round $round: the disk did not fill up" >&2; exit 1; fi
        wait "$writer" || true
        writer=
        grep -qi "no space left" "$work/writer.log" || { cat "$work/writer.log" >&2; exit 1; }
    else
        sectors=$(blockdev --getsz "$loop")
        dmsetup create "$dm" --table "0 $sectors linear $loop 0"
        mount "/dev/mapper/$dm" "$mnt"
        run_test storage_fault_setup >/dev/null 2>&1
        start_writer
        sleep "0.$((RANDOM % 9 + 1))"
        dmsetup suspend --noflush --nolockfs "$dm"
        dmsetup load "$dm" --table "0 $sectors flakey $loop 0 0 3600 1 error_writes"
        dmsetup resume "$dm"
        sleep 0.5
        kill -9 "$writer" 2>/dev/null || true
        wait "$writer" 2>/dev/null || true
        writer=
        # Unmount while writes still fail, so the page cache cannot reach the image.
        umount "$mnt"
        dmsetup suspend --noflush --nolockfs "$dm"
        dmsetup load "$dm" --table "0 $sectors linear $loop 0"
        dmsetup resume "$dm"
        mount "/dev/mapper/$dm" "$mnt"
    fi
    run_test storage_fault_verify 2>&1 | tee "$work/verify.log" | grep "^storage fault" ||
        { cat "$work/verify.log" >&2; exit 1; }
    grep -q "test result: ok. 1 passed" "$work/verify.log"
    release
done
echo "$mode: $rounds rounds passed"
