#!/bin/bash
# Spike r4: mount one thing, probe every layer Finder depends on at +3 s and +10 s, unmount.
# Usage: spikes/r4-finder-visibility/run.sh dmg|chonk|chonklocal
#   dmg         control: a 20 MB APFS disk image (hdiutil), mounted by DiskArbitration
#   chonk       chonkfs default mount (non-local)
#   chonklocal  chonkfs with `-o local`; needs a chonkfs binary with the temporary code switch (README)
# Env: CHONKFS (binary, default <repo>/target/debug/chonkfs), OUT (results dir, default a new temp dir).
# Mount safety (CLAUDE.md T1-T3): every command that may touch the mount runs through `bounded`, and the
# chonkfs daemon is only stopped with `chonkfs eject`. A timeout means a wedged mount: stop and report.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
CHONKFS=${CHONKFS:-$REPO/target/debug/chonkfs}
PROBE=$HERE/build/probe
KIND=${1:?usage: run.sh dmg|chonk|chonklocal}
OUT=${OUT:-$(mktemp -d "${TMPDIR:-/tmp}/r4-$KIND.XXXXXX")}
note() { echo "r4: $*" >&2; }
# shellcheck source=bench/lib.sh
. "$REPO/bench/lib.sh"
[ -x "$PROBE" ] || { note "build the probe first: swiftc -O -o $PROBE $HERE/probe.swift"; exit 2; }
mkdir -p "$OUT"

probe_twice() { # probe_twice <mount point>
  sleep 3
  bounded 15 /sbin/mount >"$OUT/mount.txt" 2>&1 || { note "mount(8) timed out"; exit 3; }
  bounded 20 "$PROBE" "$1" >"$OUT/probe-3s.txt" 2>&1 || { note "probe timed out"; exit 3; }
  sleep 7
  bounded 20 "$PROBE" "$1" >"$OUT/probe-10s.txt" 2>&1 || { note "probe timed out"; exit 3; }
}

case $KIND in
  dmg)
    hdiutil create -quiet -size 20m -fs APFS -volname ProbeDMG "$OUT/ProbeDMG.dmg" || exit 2
    bounded 30 hdiutil attach "$OUT/ProbeDMG.dmg" >"$OUT/attach.txt" 2>&1 || exit 2
    probe_twice /Volumes/ProbeDMG
    bounded 30 hdiutil detach /Volumes/ProbeDMG >"$OUT/detach.txt" 2>&1
    ;;
  chonk | chonklocal)
    NAME=r4$KIND
    [ "$KIND" = chonklocal ] && export CHONKFS_EXPERIMENT_LOCAL=1
    "$CHONKFS" -q create "$OUT/$NAME.chonk" || exit 2
    bounded 30 "$CHONKFS" mount --no-squeeze "$OUT/$NAME.chonk" >"$OUT/mount-cmd.txt" 2>&1 \
      || { note "mount failed or timed out"; cat "$OUT/mount-cmd.txt" >&2; exit 3; }
    probe_twice "/Volumes/$NAME"
    bounded 60 "$CHONKFS" eject "/Volumes/$NAME" >"$OUT/eject.txt" 2>&1 \
      || { note "eject failed or timed out"; cat "$OUT/eject.txt" >&2; exit 3; }
    ;;
  *) note "usage: run.sh dmg|chonk|chonklocal"; exit 2 ;;
esac
note "done: $OUT (mount.txt, probe-3s.txt, probe-10s.txt)"
