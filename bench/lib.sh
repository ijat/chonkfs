# shellcheck shell=bash
# Shared by bench.sh and profile.sh. Expects note() to be defined by the caller.

# bounded <seconds> <cmd...>: cmd's exit code, or 142 if it is still running after <seconds> (the bound
# is SECONDS-based, so the caller gets control back after between <seconds>-1 and <seconds>). cmd runs as
# a background child with this call's redirections and is polled with `kill -0`. A process stuck in
# uninterruptible sleep on a dead mount (F-R8) ignores every signal, alarm(2) included, and a blocking
# `wait` or a reader waiting for EOF would hang with it; so on timeout this sends one SIGTERM, reports
# the pid, and returns without waiting. Never read its output through $(...) or a pipe (the reader would
# wait for EOF from the stuck child): redirect it to a file.
bounded() {
  local end=$((SECONDS + $1)) pid
  shift
  "$@" &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      kill -TERM "$pid" 2>/dev/null
      note "TIMEOUT: '$*' (pid $pid) still running; sent SIGTERM once, not waiting for it"
      return 142
    fi
    sleep 0.1
  done
  wait "$pid"
}
