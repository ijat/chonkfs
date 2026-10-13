#!/bin/bash
# Mount-layer bake-off: same dev tree, same steps, on APFS / NFS loopback / macFUSE-FSKit.
# Usage: bench.sh <source-tree> <apfs|nfs|fuse> [runs]
set -u
SRC=$1 KIND=$2 RUNS=${3:-1}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=$HERE/target/release/bakeoff
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
# bounded <seconds> <cmd...>: polls cmd (a background child) and returns its exit code, or 142 after
# one SIGTERM if it is still running; never waits on it, because a mount(8) stuck in uninterruptible
# sleep on a dead daemon ignores every signal (alarm(2) too). Redirect its output to a file, never a pipe.
bounded() {
  local end=$((SECONDS + $1)) pid
  shift
  "$@" &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      kill -TERM "$pid" 2>/dev/null
      echo "TIMEOUT: '$*' (pid $pid) still running; not waiting for it" >&2
      return 142
    fi
    sleep 0.1
  done
  wait "$pid"
}
step() { # step <name> <cmd...>
  local t0 t1 rc; t0=$(now); bounded 1200 "${@:2}" >/dev/null 2>"$HERE/last-step.err"; rc=$?; t1=$(now)
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" "$1" "$(echo "$t1 - $t0" | bc)" "$rc"
  [ "$rc" != 142 ] || [ "$KIND" = apfs ] || { echo "WEDGED: step $1 didn't finish within 1200 s; not unmounting or retrying" >&2; exit 3; }
}
mount_it() {
  case $KIND in
    apfs) MNT=$HERE/bench-apfs; rm -rf "$MNT"; mkdir -p "$MNT" ;;
    nfs)  MNT=$HERE/mnt-nfs; mkdir -p "$MNT"
          "$BIN" nfs 11111 >/dev/null 2>&1 & SRV=$!; sleep 1
          bounded 20 mount_nfs -o nolocks,vers=3,tcp,rsize=1048576,wsize=1048576,actimeo=120,port=11111,mountport=11111 localhost:/ "$MNT" ;;
    fuse) MNT=$HERE/mnt-fuse; mkdir -p "$MNT"
          bounded 20 "$BIN" fuse "$MNT" -o backend=fskit,entry_timeout=120,attr_timeout=120,negative_timeout=120,volname=bakeoff; sleep 2 ;;
  esac
  [ "$KIND" = apfs ] || { bounded 10 /sbin/mount >"$HERE/mount-table.txt" && grep -q "$MNT" "$HERE/mount-table.txt"; } || { echo "mount failed" >&2; exit 1; }
}
# bounded_umount: umount(8) hangs on a dead daemon too; a timeout means wedged, so stop without retrying.
bounded_umount() {
  local rc
  bounded 10 umount "$MNT" >&2; rc=$?
  [ "$rc" != 142 ] || { echo "WEDGED: umount $MNT didn't return within 10 s; not retrying" >&2; exit 3; }
  return "$rc"
}
unmount_it() {
  case $KIND in
    apfs) rm -rf "$MNT" ;;
    nfs)  bounded_umount; kill "$SRV" 2>/dev/null; wait "$SRV" 2>/dev/null ;;
    fuse) bounded_umount ;;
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
