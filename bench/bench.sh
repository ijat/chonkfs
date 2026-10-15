#!/bin/bash
# Milestone 3/4 benchmark: the same dev tree, the same steps, on APFS and on a chonkfs volume
# (macFUSE FSKit backend). Successor of spikes/r2-bakeoff/bench.sh; the timing TSV is the same shape.
#
# Usage: bench/bench.sh <source-tree> <apfs|chonkfs|chonkfs-sync|chonkfs-squeeze> [runs]
#   apfs             plain directory on the host's APFS volume
#   chonkfs          fresh image per run, `mount --no-squeeze` (commits ~1 s after activity stops, <= 5 s while busy)
#   chonkfs-sync     fresh image per run, `mount --no-squeeze --sync` (commit before every change returns); copy-in only
#   chonkfs-squeeze  fresh image per run: copy-in, eject, `squeeze --compact` (timed), remount with
#                    --no-squeeze, the remaining steps, rm-rf, eject, `squeeze --compact` again (compact-after-rm),
#                    then `chonkfs check` on the emptied image (meta key check_after_rm_compact)
# Every chonkfs mount passes --no-squeeze so background squeeze can't run during a timed step.
# stdout: TSV  kind, run, step, seconds, exit code
# meta:   TSV  kind, run, key, value  -> appended to $BENCH_META (if set) and echoed to stderr
# Env:    CHONKFS (binary, default: <repo>/target/release/chonkfs), BENCH_SCRATCH (parent of the scratch dir,
#         default $TMPDIR), STEP_TIMEOUT (s, default 1200), COPY_TIMEOUT (s, default = STEP_TIMEOUT)
# Mount safety: every command that touches a mount (mount(8) included) runs through `bounded` (a polled
# background child, abandoned on timeout), and a timeout there stops the script (exit 3) without eject or
# retry; the daemon is only ever stopped through `chonkfs eject`; the EXIT trap ejects what this script
# mounted and removes only its own scratch dir.
set -u
SRC=${1:?usage: bench.sh <source-tree> <apfs|chonkfs|chonkfs-sync|chonkfs-squeeze> [runs]}
KIND=${2:?usage: bench.sh <source-tree> <apfs|chonkfs|chonkfs-sync|chonkfs-squeeze> [runs]}
RUNS=${3:-3}
HERE=$(cd "$(dirname "$0")" && pwd)
CHONKFS=${CHONKFS:-$HERE/../target/release/chonkfs}
STEP_TIMEOUT=${STEP_TIMEOUT:-1200}
COPY_TIMEOUT=${COPY_TIMEOUT:-$STEP_TIMEOUT}
SRC=$(cd "$SRC" && pwd)
case $KIND in apfs | chonkfs | chonkfs-sync | chonkfs-squeeze) ;; *) echo "bench: unknown kind '$KIND'" >&2; exit 2 ;; esac
[ "$KIND" = apfs ] || [ -x "$CHONKFS" ] || { echo "bench: no chonkfs binary at $CHONKFS" >&2; exit 2; }

SCRATCH=$(mktemp -d "${BENCH_SCRATCH:-${TMPDIR:-/tmp}}/chonkfs-bench.XXXXXX") || exit 2
MNT=""
MOUNTED=0
KEEP=0

now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
note() { echo "bench: $*" >&2; }
# shellcheck source=bench/lib.sh
. "$HERE/lib.sh"
meta() { # meta <key> <value>
  printf "%s\t%s\t%s\t%s\n" "$KIND" "$RUN" "$1" "$2" | tee -a "${BENCH_META:-/dev/null}" >&2
}
# is_mounted: 0 = $MNT is in the mount table, 1 = it isn't. mount(8) hangs for good once a daemon
# has died (F-R8), so it is bounded too; no answer within 10 s means a wedged mount: report and stop.
is_mounted() {
  local rc
  bounded 10 /sbin/mount >"$SCRATCH/mount-table.txt"; rc=$?
  [ "$rc" = 0 ] || wedged "mount(8) gave no answer within 10 s (rc=$rc)"
  grep -qF " on $MNT " "$SCRATCH/mount-table.txt"
}
# wedged <why>: name the daemon and stop. No eject and no retry (both would hang on a dead daemon);
# the scratch dir stays because the mount may still sit inside it.
wedged() {
  local pids
  bounded 5 /usr/bin/pgrep -f "chonkfs mount" >"$SCRATCH/pgrep.txt"
  pids=$(tr '\n' ' ' <"$SCRATCH/pgrep.txt")
  note "WEDGED: $1; mount point $MNT; chonkfs mount pid(s): ${pids:-none}; not ejecting or retrying; scratch $SCRATCH kept"
  trap - EXIT
  exit 3
}

cleanup() {
  local rc
  if [ "$MOUNTED" = 1 ] && is_mounted; then
    note "cleanup: ejecting $MNT"
    bounded 120 "$CHONKFS" eject "$MNT" >&2; rc=$?
    [ "$rc" != 142 ] || wedged "cleanup: chonkfs eject didn't return within 120 s"
    [ "$rc" = 0 ] || note "cleanup: eject failed; leaving $SCRATCH in place"
  fi
  if [ -n "$MNT" ] && is_mounted; then
    note "still mounted: $MNT (scratch $SCRATCH kept)"
    return
  fi
  [ "$KEEP" = 1 ] || rm -rf "$SCRATCH"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

step() { # step <name> <timeout> <cmd...>   (prints one TSV timing row)
  local name=$1 limit=$2 t0 t1 rc
  shift 2
  t0=$(now); bounded "$limit" "$@" >"$SCRATCH/last-step.out" 2>"$SCRATCH/last-step.err"; rc=$?; t1=$(now)
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" "$name" "$(echo "$t1 - $t0" | bc)" "$rc"
  [ "$rc" = 0 ] || { note "step $name rc=$rc: $(head -c 300 "$SCRATCH/last-step.err")"; }
  [ "$rc" != 142 ] || [ "$KIND" = apfs ] || wedged "step $name didn't finish within $limit s"
}

# Header commit counter: the larger of the two header slots (u64 LE at byte 56 of each 4 KiB slot).
img_seq() {
  local a b
  a=$(od -An -t u8 -j 56 -N 8 "$1" | tr -d ' '); b=$(od -An -t u8 -j 4152 -N 8 "$1" | tr -d ' ')
  echo $((a > b ? a : b))
}

# Tree fingerprint: counts and bytes, then (separately) "md5 path" for every file, relative to the root.
# dist/ (vite's output) is not part of the source tree.
tree_counts() {
  local files dirs links bytes
  files=$(find "$1" -type f -not -path "$1/dist/*" | wc -l | tr -d ' ')
  dirs=$(find "$1" -type d -not -path "$1/dist" -not -path "$1/dist/*" | wc -l | tr -d ' ')
  links=$(find "$1" -type l -not -path "$1/dist/*" | wc -l | tr -d ' ')
  bytes=$(find "$1" -type f -not -path "$1/dist/*" -print0 | xargs -0 stat -f %z | awk '{s+=$1} END{printf "%d", s}')
  echo "files=$files dirs=$dirs links=$links bytes=$bytes"
}
tree_hashes() { # sorted "md5 ./relative/path"; .git/index is left out: `git status` refreshes it (same size, new stat data)
  find "$1" -type f -not -path "$1/dist/*" -not -path "$1/.git/index" -print0 | xargs -0 -n 500 md5 -r | sed "s# $1/# ./#" | sort -k2
}

tree_links() { # sorted "./relative/path -> target"
  find "$1" -type l -not -path "$1/dist/*" -print0 | xargs -0 -n 200 stat -f '%N -> %Y' | sed "s#^$1/#./#" | sort
}

verify_tree() { # verify_tree <dir>: compares against the source; prints result; returns 0 when equal
  local d=$1 got ok=0
  got=$(tree_counts "$d")
  meta tree_counts "$got"
  [ "$got" = "$SRC_COUNTS" ] || { note "COUNT MISMATCH: source '$SRC_COUNTS' vs volume '$got'"; ok=1; }
  tree_hashes "$d" >"$SCRATCH/dst.md5"
  if cmp -s "$SCRATCH/src.md5" "$SCRATCH/dst.md5"; then meta content_md5 identical
  else note "CONTENT MISMATCH: $(diff "$SCRATCH/src.md5" "$SCRATCH/dst.md5" | head -5 | tr '\n' ' ')"; meta content_md5 DIFFERENT; ok=1; fi
  tree_links "$d" >"$SCRATCH/dst.links"
  if cmp -s "$SCRATCH/src.links" "$SCRATCH/dst.links"; then meta symlink_targets identical
  else note "SYMLINK MISMATCH: $(diff "$SCRATCH/src.links" "$SCRATCH/dst.links" | head -5 | tr '\n' ' ')"; meta symlink_targets DIFFERENT; ok=1; fi
  return $ok
}

# verify <dir>: verify_tree on the volume, bounded like a step (find/stat/md5 hang on a dead mount);
# a timeout on a chonkfs kind stops the script, any other failure marks the run.
verify() {
  local rc
  bounded "$STEP_TIMEOUT" verify_tree "$1"; rc=$?
  [ "$rc" != 142 ] || [ "$KIND" = apfs ] || wedged "verify didn't finish within $STEP_TIMEOUT s"
  [ "$rc" = 0 ] || VERIFY_FAILED=1
}

copy_in() {
  step copy-in "$COPY_TIMEOUT" cp -R "$SRC" "$MNT/tree"
  if [ "$KIND" != apfs ]; then SEQ_COPY=$(img_seq "$IMG"); fi
  if [ "$KIND" != apfs ]; then
    meta image_bytes_after_copy "apparent=$(stat -f %z "$IMG") allocated_kib=$(du -k "$IMG" | cut -f1)"
  fi
}

run_steps() { # the spike's steps, in the spike's order; $1 = full|copy-only
  copy_in
  if [ "$1" = copy-only ]; then verify "$MNT/tree"; return; fi
  read_steps
}

read_steps() { # find .. vite-build, the md5 verification (it sees what the steps left behind), rm-rf
  local d=$MNT/tree
  step find-1 "$STEP_TIMEOUT" find "$d"
  step find-2 "$STEP_TIMEOUT" find "$d"
  step stat-all "$STEP_TIMEOUT" du -sk "$d"
  step read-all "$STEP_TIMEOUT" tar -cf /dev/null -C "$d" .
  step rg "$STEP_TIMEOUT" rg -uu -c useState "$d"
  step git-status "$STEP_TIMEOUT" git -C "$d" status --porcelain
  step typecheck "$STEP_TIMEOUT" bash -c "cd '$d' && ./node_modules/.bin/tsc -p tsconfig.app.json --noEmit"
  step vite-build "$STEP_TIMEOUT" bash -c "cd '$d' && ./node_modules/.bin/vite build --logLevel silent"
  verify "$d" # no timing row; before rm-rf so it sees what the steps left behind
  step rm-rf "$STEP_TIMEOUT" rm -rf "$d"
}

# image_meta <key>: apparent size and allocated KiB of the (unmounted) image.
image_meta() { meta "$1" "apparent=$(stat -f %z "$IMG") allocated_kib=$(du -k "$IMG" | cut -f1)"; }

# check_meta <key>: `chonkfs check` on the unmounted image; its verdict and the lines that say where the
# space went (data, packed, metadata, space) go to the meta TSV. Returns check's exit code.
check_meta() {
  local rc
  bounded 600 "$CHONKFS" check "$IMG" >"$SCRATCH/check-$1.out" 2>&1; rc=$?
  meta "$1" "rc=$rc: $(tail -n 1 "$SCRATCH/check-$1.out")"
  meta "$1.lines" "$(grep -E '^(roots|data|packed|metadata|space) ' "$SCRATCH/check-$1.out" | tr -s ' ' | tr '\n' ';')"
  return $rc
}

# squeeze_step <step name> <meta key>: `chonkfs squeeze --compact` on the unmounted image, timed like a
# step; the report it prints and the image size afterwards go to the meta TSV.
squeeze_step() {
  step "$1" "$STEP_TIMEOUT" "$CHONKFS" squeeze --compact "$IMG"
  meta "$2.report" "$(tr '\n' ';' <"$SCRATCH/last-step.out")"
  image_meta "$2"
}

# mount_image <step name>: mount $IMG on $MNT with --no-squeeze, bounded; prints the timing row.
mount_image() {
  local t0 rc
  t0=$(now)
  # shellcheck disable=SC2086
  bounded 120 "$CHONKFS" mount --no-squeeze $SYNC_FLAG --log-file "$SCRATCH/daemon-$RUN-$1.log" "$IMG" "$MNT" >&2; rc=$?
  [ "$rc" != 142 ] || wedged "chonkfs mount didn't return within 120 s"
  [ "$rc" = 0 ] || { note "mount failed"; exit 1; }
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" "$1" "$(echo "$(now) - $t0" | bc)" 0
  MOUNTED=1
  is_mounted || { note "mount point not in mount table"; exit 1; }
}

# eject_image <step name>: eject $MNT, bounded; prints the timing row.
eject_image() {
  local t0 rc
  t0=$(now)
  bounded 180 "$CHONKFS" eject "$MNT" >&2; rc=$?
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" "$1" "$(echo "$(now) - $t0" | bc)" "$rc"
  [ "$rc" != 142 ] || wedged "chonkfs eject didn't return within 180 s"
  [ "$rc" = 0 ] || { note "eject failed (rc=$rc)"; exit 1; }
  MOUNTED=0
}

note "source $SRC; kind $KIND; $RUNS runs; scratch $SCRATCH"
note "sanity baseline: fingerprinting the source tree"
RUN=0
SRC_COUNTS=$(tree_counts "$SRC")
tree_hashes "$SRC" >"$SCRATCH/src.md5"
tree_links "$SRC" >"$SCRATCH/src.links"
meta source_counts "$SRC_COUNTS"
VERIFY_FAILED=0

for RUN in $(seq 1 "$RUNS"); do
  if [ "$KIND" = apfs ]; then
    MNT=$SCRATCH/apfs-$RUN; mkdir "$MNT" || exit 1
    run_steps full
    rm -rf "$MNT"
    continue
  fi
  IMG=$SCRATCH/bench-$RUN.chonk
  MNT=$SCRATCH/mnt-$RUN; mkdir "$MNT" || exit 1
  "$CHONKFS" create "$IMG" >/dev/null || { note "create failed"; exit 1; }
  SEQ0=$(img_seq "$IMG")
  SYNC_FLAG=""; [ "$KIND" = chonkfs-sync ] && SYNC_FLAG="--sync"
  mount_image mount
  if [ "$KIND" = chonkfs-squeeze ]; then
    copy_in
    eject_image eject-copy
    squeeze_step squeeze image_after_squeeze
    SRC_BYTES=$(echo "$SRC_COUNTS" | sed -n 's/.*bytes=\([0-9]*\)/\1/p')
    meta ratio_source_over_image "$SRC_BYTES / $(stat -f %z "$IMG") = $(echo "scale=3; $SRC_BYTES / $(stat -f %z "$IMG")" | bc)"
    t0=$(now); check_meta check_after_squeeze || VERIFY_FAILED=1
    printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" check-after-squeeze "$(echo "$(now) - $t0" | bc)" 0
    mount_image remount
    read_steps
    eject_image eject
    squeeze_step compact-after-rm image_after_rm_compact
    check_meta check_after_rm_compact || VERIFY_FAILED=1
  else
    if [ "$KIND" = chonkfs-sync ]; then run_steps copy-only; else run_steps full; fi
    eject_image eject
  fi
  SEQ_END=$(img_seq "$IMG")
  meta commits "copy_in=$((SEQ_COPY - SEQ0)) total=$((SEQ_END - SEQ0)) (header sequence $SEQ0 -> $SEQ_COPY after copy-in -> $SEQ_END after eject)"
  meta image_bytes_final "apparent=$(stat -f %z "$IMG") allocated_kib=$(du -k "$IMG" | cut -f1)"
  t0=$(now)
  bounded 600 "$CHONKFS" check "$IMG" >"$SCRATCH/check-$RUN.out" 2>&1; rc=$?
  printf "%s\t%s\t%s\t%.2f\t%s\n" "$KIND" "$RUN" check "$(echo "$(now) - $t0" | bc)" "$rc"
  meta check "rc=$rc: $(tail -n 1 "$SCRATCH/check-$RUN.out")"
  if [ "$rc" != 0 ]; then VERIFY_FAILED=1; KEEP=1; note "check failed; keeping $SCRATCH (image $IMG)"; else rm -f "$IMG"; fi
done
[ "$VERIFY_FAILED" = 0 ] || { note "SANITY CHECKS FAILED"; exit 1; }
