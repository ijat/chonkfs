#!/bin/bash
# Per-step latency profiles of a chonkfs mount (`chonkfs mount --profile`), for finding where time goes.
# Not a benchmark: profiling adds overhead, and each step runs in its own mount (cold FSKit caches), so
# use bench.sh for numbers to compare with APFS.
#
# Usage: bench/profile.sh <source-tree> <out-dir>
#   writes <out-dir>/<step>.txt (the daemon's report) and <out-dir>/steps.tsv (step, seconds, exit code)
# Env: CHONKFS (binary, default: <repo>/target/release/chonkfs), BENCH_SCRATCH, STEP_TIMEOUT (s, default 1200)
# Mount safety as in bench.sh: mount-touching commands run through `bounded`, the daemon is only stopped
# with `chonkfs eject`, and a timeout stops the script (exit 3) without eject or retry.
set -u
SRC=${1:?usage: profile.sh <source-tree> <out-dir>}
OUT=${2:?usage: profile.sh <source-tree> <out-dir>}
HERE=$(cd "$(dirname "$0")" && pwd)
CHONKFS=${CHONKFS:-$HERE/../target/release/chonkfs}
STEP_TIMEOUT=${STEP_TIMEOUT:-1200}
SRC=$(cd "$SRC" && pwd)
mkdir -p "$OUT" && OUT=$(cd "$OUT" && pwd)
[ -x "$CHONKFS" ] || { echo "profile: no chonkfs binary at $CHONKFS" >&2; exit 2; }

SCRATCH=$(mktemp -d "${BENCH_SCRATCH:-${TMPDIR:-/tmp}}/chonkfs-profile.XXXXXX") || exit 2
IMG=$SCRATCH/profile.chonk
MNT=$SCRATCH/mnt
MOUNTED=0

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
note() { echo "profile: $*" >&2; }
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

# profile_step <name> <cmd...>: mount with --profile, run cmd, eject (which writes the report).
profile_step() {
  local name=$1 t0 t1 rc
  shift
  bounded 120 "$CHONKFS" mount --profile "$OUT/$name.txt" --log-file "$SCRATCH/daemon.log" "$IMG" "$MNT" >&2
  rc=$?
  [ "$rc" != 142 ] || wedged "chonkfs mount didn't return within 120 s"
  [ "$rc" = 0 ] || { note "mount failed"; exit 1; }
  MOUNTED=1
  t0=$(now); bounded "$STEP_TIMEOUT" "$@" >/dev/null 2>"$SCRATCH/step.err"; rc=$?; t1=$(now)
  [ "$rc" != 142 ] || wedged "step $name didn't finish within $STEP_TIMEOUT s"
  [ "$rc" = 0 ] || note "step $name rc=$rc: $(head -c 300 "$SCRATCH/step.err")"
  printf "%s\t%.2f\t%s\n" "$name" "$(echo "$t1 - $t0" | bc)" "$rc" | tee -a "$OUT/steps.tsv"
  eject
}

mkdir "$MNT" || exit 1
"$CHONKFS" create "$IMG" >/dev/null || { note "create failed"; exit 1; }
: >"$OUT/steps.tsv"
D=$MNT/tree
profile_step copy-in cp -R "$SRC" "$D"
profile_step find find "$D"
profile_step stat-all du -sk "$D"
profile_step read-all tar -cf /dev/null -C "$D" .
profile_step git-status git -C "$D" status --porcelain
profile_step rm-rf rm -rf "$D"
