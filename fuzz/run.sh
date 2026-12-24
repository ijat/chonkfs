#!/bin/bash
# Builds and runs the libFuzzer driver in fuzz/ on the pinned stable
# toolchain (no cargo-fuzz, no nightly, no sanitizer). See fuzz/README.md.
#
#   run.sh build                        build every driver binary
#   run.sh seed                         write the seed corpora to fuzz/corpus/<target>/
#   run.sh canary                       check the harness against known-bad inputs
#   run.sh smoke [secs=60]              every target for <secs>, prints exec/s and coverage
#   run.sh campaign <target> [secs=1800] [workers=5]
#   run.sh repro <target> <file>        run one input once
#
# Writes and removes files only under fuzz/{corpus,artifacts,logs,target}.
# Never touches a mount.
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT" || exit 1

TARGETS="header records rows pack recovery meta_block volume image repair key_file sealed"
HOST=$(rustc -vV | sed -n 's/^host: //p')
BIN_DIR="fuzz/target/$HOST/release"

# libFuzzer limits (plan decision D6): one input normally takes milliseconds,
# and the legitimate per-request allocations stay under ~18 MB.
TIMEOUT=10
RSS_MB=2048

die() {
    echo "run.sh: $*" >&2
    exit 1
}

# The coverage instrumentation libFuzzer needs, without a nightly toolchain
# (probe P-FUZZ). It only works with an explicit --target: that keeps the
# flags off build scripts, which fail to compile under them. Passed to the
# one cargo call, never exported.
build() {
    RUSTFLAGS="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=4 \
-Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
-Cllvm-args=-sanitizer-coverage-pc-table \
-Cllvm-args=-sanitizer-coverage-trace-compares --cfg fuzzing" \
        cargo build --release --manifest-path fuzz/Cargo.toml --target "$HOST" || die "build failed"
}

need_bin() {
    [ -x "$BIN_DIR/$1" ] || die "$BIN_DIR/$1 is missing: run 'run.sh build'"
}

# Runs "$@" in the background with output to $OUT_FILE, waits at most $1
# seconds, then sends one SIGTERM and stops waiting. Sets STATUS (the exit
# status, or 124 on a timeout). A safety net only: libFuzzer enforces its own
# limits.
bounded() {
    local limit=$1
    shift
    "$@" >"$OUT_FILE" 2>&1 &
    local pid=$!
    local waited=0
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge "$limit" ]; then
            kill -TERM "$pid" 2>/dev/null
            STATUS=124
            return
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$pid"
    STATUS=$?
}

# The largest file under $1, in bytes.
largest_file() {
    local max=0 size f
    for f in "$1"/*; do
        [ -f "$f" ] || continue
        size=$(wc -c <"$f")
        [ "$size" -gt "$max" ] && max=$size
    done
    echo "$max"
}

# -max_len per target: the parsers' fixed input sizes, and for the three
# whole-image targets the largest seed plus room to grow.
max_len() {
    case $1 in
        header | records | rows) echo 4096 ;;
        # One byte over the longest key file that is read at all.
        key_file) echo 4097 ;;
        # A selector and the longest sealed pack.
        sealed) echo 1052673 ;;
        meta_block) echo 20488 ;;
        pack) echo 1052740 ;;
        # 32 blocks and the headers. A pack's 257 shards cost ~20 ms an
        # execution with the coverage instrumentation, and the checks that
        # bound reconstruct do not depend on k; every k is reached by the
        # unit tests and the seeds.
        recovery) echo 135168 ;;
        volume | image | repair) echo $(($(largest_file "fuzz/corpus/$1") + 65536)) ;;
        *) die "unknown target $1" ;;
    esac
}

check_target() {
    case " $TARGETS " in
        *" $1 "*) ;;
        *) die "unknown target '$1' (one of: $TARGETS)" ;;
    esac
}

seed() {
    cargo run --quiet -p chonkfs-fuzz --example write_seeds -- fuzz/corpus
}

# Expects one libFuzzer outcome: a non-zero exit, an artifact with the given prefix in $dir, and (optionally) a pattern in the
# output.
expect_finding() {
    local what=$1 dir=$2 prefix=$3 pattern=$4
    if [ "$STATUS" -eq 0 ]; then
        echo "FAIL $what: exit 0, libFuzzer did not report it" >&2
        return 1
    fi
    if ! ls "$dir/$prefix"-* >/dev/null 2>&1; then
        echo "FAIL $what: no $prefix-* artifact in $dir (exit $STATUS)" >&2
        tail -n 20 "$OUT_FILE" >&2
        return 1
    fi
    if [ -n "$pattern" ] && ! grep -q "$pattern" "$OUT_FILE"; then
        echo "FAIL $what: no '$pattern' in the output" >&2
        tail -n 20 "$OUT_FILE" >&2
        return 1
    fi
    echo "ok   $what (exit $STATUS, $(ls "$dir/$prefix"-* | head -n 1 | xargs basename))"
}

canary() {
    need_bin canary
    local bin="$BIN_DIR/canary"
    local work=fuzz/artifacts/canary
    rm -rf "$work"
    mkdir -p fuzz/logs
    # A single-file run reports a finding but writes no artifact; a campaign
    # runs on a corpus directory, so the checks do the same (one input each).
    local kind
    for kind in panic hang oom ok; do
        mkdir -p "$work/in-$kind" "$work/art-$kind"
    done
    printf 'PANIC input' >"$work/in-panic/seed"
    printf 'HANG input' >"$work/in-hang/seed"
    printf 'OOM input' >"$work/in-oom/seed"
    printf 'harmless' >"$work/in-ok/seed"
    OUT_FILE="$work/out.txt"
    local failed=0

    bounded 60 "$bin" -runs=1000 -artifact_prefix="$work/art-ok/" "$work/in-ok"
    if [ "$STATUS" -ne 0 ]; then
        echo "FAIL harmless input: exit $STATUS" >&2
        failed=1
    else
        echo "ok   harmless input exits 0"
    fi
    grep -E 'Loaded [0-9]+ modules' "$OUT_FILE" | head -n 1

    bounded 60 "$bin" -runs=1000 -artifact_prefix="$work/art-panic/" "$work/in-panic"
    expect_finding "PANIC reported as a crash" "$work/art-panic" crash "" || failed=1

    bounded 60 "$bin" -runs=1000 -timeout=2 -artifact_prefix="$work/art-hang/" "$work/in-hang"
    expect_finding "HANG reported as a timeout" "$work/art-hang" timeout "" || failed=1

    bounded 120 "$bin" -runs=1000 -rss_limit_mb=512 -artifact_prefix="$work/art-oom/" "$work/in-oom"
    expect_finding "OOM reported as out-of-memory" "$work/art-oom" oom "out-of-memory" || failed=1

    # Fork mode must go on past a crash, or a campaign would stop at the
    # first finding.
    local corpus="$work/fork-corpus"
    mkdir -p "$corpus" "$work/fork-art"
    cp "$work/in-panic/seed" "$corpus/panic"
    cp "$work/in-ok/seed" "$corpus/ok"
    local start=$SECONDS
    bounded 120 "$bin" -fork=2 -ignore_crashes=1 -max_total_time=20 \
        -artifact_prefix="$work/fork-art/" "$corpus"
    local took=$((SECONDS - start))
    if [ "$STATUS" -ne 0 ] || [ "$took" -lt 18 ]; then
        echo "FAIL fork mode did not run on past a crash: exit $STATUS after ${took}s" >&2
        tail -n 20 "$OUT_FILE" >&2
        failed=1
    elif ! ls "$work"/fork-art/crash-* >/dev/null 2>&1; then
        echo "FAIL fork mode: the crash left no artifact" >&2
        failed=1
    else
        echo "ok   fork mode ran ${took}s past a crash and kept its artifact"
    fi
    grep -E '^(#|INFO: (Seed|Loaded))' "$OUT_FILE" | tail -n 3

    [ "$failed" -eq 0 ] || die "canary FAILED: the harness cannot be trusted"
    echo "canary passed"
}

# One timed run of $1 on its seed corpus; prints the first and last stats.
run_target() {
    local target=$1 secs=$2
    shift 2
    need_bin "$target"
    mkdir -p "fuzz/corpus/$target" "fuzz/artifacts/$target" fuzz/logs
    local log="fuzz/logs/$target-$(date -u +%Y%m%dT%H%M%SZ).log"
    "$BIN_DIR/$target" -max_total_time="$secs" -timeout=$TIMEOUT -rss_limit_mb=$RSS_MB \
        -max_len="$(max_len "$target")" -artifact_prefix="fuzz/artifacts/$target/" \
        "$@" "fuzz/corpus/$target" >"$log" 2>&1
    local status=$?
    echo "== $target: exit $status, log $log"
    grep -E 'INITED|^#[0-9]+: cov' "$log" | head -n 1
    grep -E 'DONE|^#[0-9]+.*(cov|exec/s)' "$log" | tail -n 1
    local found
    found=$(ls "fuzz/artifacts/$target/" 2>/dev/null | wc -l | tr -d ' ')
    echo "   $found artifact(s) in fuzz/artifacts/$target/"
    return "$status"
}

smoke() {
    local secs=${1:-60} t failed=0
    for t in $TARGETS; do
        if ! run_target "$t" "$secs"; then
            failed=1
            # A plain run stops at the first finding; go on in fork mode so
            # the target's throughput and coverage are still measured. That
            # exec/s is depressed by the restarts after each finding.
            echo "   finding in $t: continuing for ${secs}s in fork mode"
            run_target "$t" "$secs" -fork=1 -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1
        fi
    done
    [ "$failed" -eq 0 ] || die "smoke: at least one target reported a finding"
}

campaign() {
    local target=${1:-} secs=${2:-1800} workers=${3:-5}
    [ -n "$target" ] || die "usage: run.sh campaign <target> [secs] [workers]"
    check_target "$target"
    run_target "$target" "$secs" -fork="$workers" -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1
}

repro() {
    [ $# -eq 2 ] || die "usage: run.sh repro <target> <file>"
    check_target "$1"
    need_bin "$1"
    "$BIN_DIR/$1" -timeout=$TIMEOUT -rss_limit_mb=$RSS_MB "$2"
}

case ${1:-} in
    build) build ;;
    seed) seed ;;
    canary) canary ;;
    smoke) smoke "${2:-60}" ;;
    campaign) shift && campaign "$@" ;;
    repro) shift && repro "$@" ;;
    *) die "usage: run.sh build|seed|canary|smoke [secs]|campaign <target> [secs] [workers]|repro <target> <file>" ;;
esac
