#!/bin/bash
# Scratch: per-request cost of Apple's own FSKit module (exFAT disk image, no macFUSE) vs APFS vs chonkfs
# (macFUSE FSKit backend), plus the tree steps on exFAT. Every mount-touching command is bounded.
set -u
S=$1
R=/Users/ijat/Projects/chonkfs
C=$R/target/release/chonkfs
TREE=$S/src/tree
note() { echo "floor: $*" >&2; }
# shellcheck source=/dev/null
. "$R/bench/lib.sh"
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
W=$(mktemp -d "$S/floor.XXXX")
OUT=$S/floor-results.tsv
: >"$OUT"
wedged() { note "WEDGED: $1; stopping, nothing retried; work dir $W kept"; exit 3; }

# statloop <label> <file>: 20,000 stat() calls on one file, µs per call.
statloop() {
  bounded 120 python3 -I -c '
import os, sys, time
p = sys.argv[1]; n = 20000
os.stat(p)
t = time.perf_counter()
for _ in range(n): os.stat(p)
print(f"{(time.perf_counter() - t) / n * 1e6:.1f}")' "$2" >"$W/stat.out" || wedged "stat loop on $1"
  printf "statloop\t%s\t%s\n" "$1" "$(cat "$W/stat.out")" | tee -a "$OUT"
}
step() { # step <kind> <name> <cmd...>
  local t0 rc
  t0=$(now); bounded 1200 "${@:3}" >/dev/null 2>"$W/step.err"; rc=$?
  [ "$rc" != 142 ] || wedged "step $2 on $1"
  printf "step\t%s\t%s\t%.2f\t%s\n" "$1" "$2" "$(echo "$(now) - $t0" | bc)" "$rc" | tee -a "$OUT"
}

# APFS baseline
echo x >"$W/apfs-file"
statloop apfs "$W/apfs-file"

# exFAT image through Apple's FSKit module
bounded 120 hdiutil create -size 2g -fs ExFAT -volname FLOOR "$W/exfat.dmg" >"$W/create.out" 2>&1 || { note "create failed: $(cat "$W/create.out")"; exit 1; }
mkdir "$W/exmnt"
bounded 60 hdiutil attach -nobrowse -mountpoint "$W/exmnt" "$W/exfat.dmg" >"$W/attach.out" 2>&1 || { note "attach failed: $(cat "$W/attach.out")"; exit 1; }
DEV=$(awk '/exmnt/ {print $1}' "$W/attach.out")
bounded 10 /sbin/mount >"$W/table.txt" || wedged "mount(8)"
printf "mount\t%s\n" "$(grep -F "$W/exmnt" "$W/table.txt")" | tee -a "$OUT"
echo x >"$W/exmnt/file"
statloop exfat-fskit "$W/exmnt/file"
D=$W/exmnt/tree
step exfat copy-in cp -R "$TREE" "$D"
step exfat find-1 find "$D"
step exfat find-2 find "$D"
step exfat stat-all du -sk "$D"
step exfat read-all tar -cf /dev/null -C "$D" .
step exfat rm-rf rm -rf "$D"
bounded 60 hdiutil detach "$DEV" >"$W/detach.out" 2>&1 || wedged "hdiutil detach $DEV: $(cat "$W/detach.out")"

# chonkfs through macFUSE (same stat loop)
"$C" create "$W/c.chonk" >/dev/null
mkdir "$W/cmnt"
bounded 120 "$C" mount --log-file "$W/d.log" "$W/c.chonk" "$W/cmnt" >&2 || { note "chonkfs mount failed"; exit 1; }
echo x >"$W/cmnt/file"
statloop chonkfs-macfuse "$W/cmnt/file"
bounded 180 "$C" eject "$W/cmnt" >&2 || wedged "chonkfs eject"
rm -rf "$W"
