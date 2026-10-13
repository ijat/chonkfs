#!/bin/bash
# Concurrency experiment: does chonkfs (through macFUSE's FSKit backend) get faster when the client keeps
# several requests in flight, and what serializes them? Runs bench/parallel.py's phases (copy, stat, read,
# rm over the tree's regular files) with 1..16 threads on APFS and on chonkfs. Each chonkfs phase runs in
# its own `chonkfs mount --profile`, so lock waits (core.epoch_wait, redb.begin_write, ...) are reported.
#
# Usage: bench/parallel.sh <source-tree> <out-dir> [threads...]   (default threads: 1 2 4 8 16)
#   writes <out-dir>/times.tsv (kind, phase, threads, seconds, files) and <out-dir>/<phase>-<N>.txt
# Env: CHONKFS, BENCH_SCRATCH, STEP_TIMEOUT (s, default 1200)
# Mount safety as in bench.sh: mount-touching commands run through `bounded`, the daemon is only stopped
# with `chonkfs eject`, and a timeout stops the script (exit 3) without eject or retry.
set -u
SRC=${1:?usage: parallel.sh <source-tree> <out-dir> [threads...]}
OUT=${2:?usage: parallel.sh <source-tree> <out-dir> [threads...]}
shift 2
THREADS=${*:-1 2 4 8 16}
HERE=$(cd "$(dirname "$0")" && pwd)
CHONKFS=${CHONKFS:-$HERE/../target/release/chonkfs}
STEP_TIMEOUT=${STEP_TIMEOUT:-1200}
SRC=$(cd "$SRC" && pwd)
mkdir -p "$OUT" && OUT=$(cd "$OUT" && pwd)
[ -x "$CHONKFS" ] || { echo "parallel: no chonkfs binary at $CHONKFS" >&2; exit 2; }

SCRATCH=$(mktemp -d "${BENCH_SCRATCH:-${TMPDIR:-/tmp}}/chonkfs-parallel.XXXXXX") || exit 2
MNT=$SCRATCH/mnt
MOUNTED=0

note() { echo "parallel: $*" >&2; }
# shellcheck source=bench/lib.sh
. "$HERE/lib.sh"

wedged() {
  note "WEDGED: $1; mount point $MNT; not ejecting or retrying; scratch $SCRATCH kept"
  trap - EXIT
  exit 3
}
eject() {
  local rc
  bounded 180 "$CHONKFS" eject "$MNT" >&2; rc=$?
  [ "$rc" != 142 ] || wedged "chonkfs eject didn't return within 180 s"
  [ "$rc" = 0 ] || { note "eject failed (rc=$rc); scratch $SCRATCH kept"; trap - EXIT; exit 1; }
  MOUNTED=0
}
cleanup() {
  [ "$MOUNTED" = 0 ] || eject
  rm -rf "$SCRATCH"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# phase <kind> <phase> <threads> <dst>: one timed run of parallel.py, appended to times.tsv.
phase() {
  local rc
  bounded "$STEP_TIMEOUT" python3 -I "$HERE/parallel.py" "$2" "$3" "$SRC" "$4" >"$SCRATCH/phase.out" 2>"$SCRATCH/phase.err"
  rc=$?
  [ "$rc" != 142 ] || [ "$1" = apfs ] || wedged "phase $2 ($3 threads) didn't finish within $STEP_TIMEOUT s"
  [ "$rc" = 0 ] || { note "phase $2 ($3 threads) rc=$rc: $(head -c 300 "$SCRATCH/phase.err")"; exit 1; }
  printf "%s\t%s\n" "$1" "$(cat "$SCRATCH/phase.out")" | tee -a "$OUT/times.tsv"
}

: >"$OUT/times.tsv"
mkdir "$MNT" || exit 1
for n in $THREADS; do
  rm -rf "$SCRATCH/apfs"
  for p in copy stat read rm; do phase apfs "$p" "$n" "$SCRATCH/apfs"; done

  IMG=$SCRATCH/parallel-$n.chonk
  "$CHONKFS" create "$IMG" >/dev/null || { note "create failed"; exit 1; }
  for p in copy stat read rm; do
    bounded 120 "$CHONKFS" mount --profile "$OUT/$p-$n.txt" --log-file "$SCRATCH/daemon.log" "$IMG" "$MNT" >&2
    rc=$?
    [ "$rc" != 142 ] || wedged "chonkfs mount didn't return within 120 s"
    [ "$rc" = 0 ] || { note "mount failed"; exit 1; }
    MOUNTED=1
    phase chonkfs "$p" "$n" "$MNT/tree"
    eject
  done
  rm -f "$IMG"
done
