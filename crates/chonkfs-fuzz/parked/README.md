# Parked findings

Repros of findings inside redb itself (a panic, hang or unbounded allocation
in a dependency chonkfs pins), kept for the upstream report. One directory
per target, one file per finding, raw bytes as the target takes them.

**No test reads this directory.** A repro here may hang or exhaust memory, and
a gate that replayed it would too. To look at one, run it by hand, bounded in
time and memory.
