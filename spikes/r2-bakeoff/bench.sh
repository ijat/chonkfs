#!/bin/bash
# Mount-layer bake-off: same dev tree, same steps, on APFS / NFS loopback / macFUSE-FSKit.
# Usage: bench.sh <source-tree> <apfs|nfs|fuse> [runs]
set -u
SRC=$1 KIND=$2 RUNS=${3:-1}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$HERE/target/release/bakeoff
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
step() { # step <name> <cmd...>
  local t0 t1 rc; t0=$(now); "${@:2}" >/dev/null 2>"$HERE/last-step.err"; rc=$?; t1=$(now)
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" "$1" "$(echo "$t1 - $t0" | bc)" "$rc"
}
mount_it() {
  case $KIND in
    apfs) MNT=$HERE/bench-apfs; rm -rf "$MNT"; mkdir -p "$MNT" ;;
    nfs)  MNT=$HERE/mnt-nfs; mkdir -p "$MNT"
          "$BIN" nfs 11111 >/dev/null 2>&1 & SRV=$!; sleep 1
          mount_nfs -o nolocks,vers=3,tcp,rsize=1048576,wsize=1048576,actimeo=120,port=11111,mountport=11111 localhost:/ "$MNT" ;;
    fuse) MNT=$HERE/mnt-fuse; mkdir -p "$MNT"
          "$BIN" fuse "$MNT" -o backend=fskit,entry_timeout=120,attr_timeout=120,negative_timeout=120,volname=bakeoff; sleep 2 ;;
  esac
  [ "$KIND" = apfs ] || { perl -e 'alarm 10; exec @ARGV' /sbin/mount | grep -q "$MNT"; } || { echo "mount failed" >&2; exit 1; }
}
unmount_it() {
  case $KIND in
    apfs) rm -rf "$MNT" ;;
    nfs)  umount "$MNT"; kill "$SRV" 2>/dev/null; wait "$SRV" 2>/dev/null ;;
    fuse) umount "$MNT" ;;
  esac
}
for RUN in $(seq 1 "$RUNS"); do
  mount_it
  D=$MNT/tree
  step copy-in      cp -R "$SRC" "$D"
  step find-1       find "$D"
  step find-2       find "$D"
  step stat-all     du -sk "$D"
  step read-all     tar -cf /dev/null -C "$D" .
  step rg           rg -uu -c useState "$D"
  step git-status   git -C "$D" status --porcelain
  step typecheck    bash -c "cd '$D' && ./node_modules/.bin/tsc --noEmit"
  step vite-build   bash -c "cd '$D' && ./node_modules/.bin/vite build --logLevel silent"
  step rm-rf        rm -rf "$D"
  unmount_it
done
