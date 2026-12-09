#!/usr/bin/env bash
# The one live run of chonkfs.app: launch, reopen, open a document, SIGTERM
# (D31, D44, D50). Run it in a logged-in GUI session.
#
#   apps/desktop/smoke.sh [path/to/chonkfs.app]    default: target/chonkfs.app
#   apps/desktop/smoke.sh --help
#
# What it does to your session: a menu bar icon appears, then the App's window
# takes the front (don't type meanwhile), about a minute in all.
#
# Isolation: the App runs with HOME set to a temp folder this script makes and
# deletes (`open --env HOME=...`), so its state, the CLI's registry and every
# log live there. It touches no mount: it creates one image with the bundled
# CLI and never mounts it. It refuses to start while any chonkfs-app runs. At
# the end it unregisters the bundle from Launch Services (`lsregister -u`,
# checked by dump count), re-registers an installed ~/Applications/chonkfs.app
# if there is one, and checks that your real App state folder, its log and the
# login plist are unchanged. A failed check stops the run after that cleanup.
# The App is only ever ended with SIGTERM.
#
# Steps, each checked through the App's log and `lsappinfo`:
#   1  launch with --login: logged as login mode, tray placed, no window; UIElement
#   2  reopen (a second `open -a`): logged, window shown; Foreground (policy switch)
#   3  open a .chonk with the App: logged with its path, mount sheet shown
#   4  SIGTERM: exits within 5 s and leaves no child of the bundle's CLI
set -uo pipefail

LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
STEP_WAIT=20 # seconds to wait for a log line or a state to show up
EXIT_WAIT=5  # seconds the App gets to end after SIGTERM

usage() {
  sed -n '2,/^set -uo/p' "${BASH_SOURCE[0]}" | sed -e '/^set -uo/d' -e 's/^# \{0,1\}//'
}

note() { echo "smoke: $*"; }
fail() {
  echo "smoke: FAIL: $*" >&2
  exit 1
}
ok() { echo "smoke: ok: $*"; }

# bounded <seconds> <cmd...>: runs cmd in the background and polls it; on timeout
# sends one SIGTERM and returns 142 without waiting (T3: a stuck child is
# abandoned, never waited for and never killed harder). Output goes to
# $BOUNDED_OUT, never through a pipe.
bounded() {
  local end=$((SECONDS + $1)) pid
  shift
  "$@" >"$BOUNDED_OUT" 2>&1 &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if [ "$SECONDS" -ge "$end" ]; then
      kill -TERM "$pid" 2>/dev/null
      echo "smoke: TIMEOUT: '$*' (pid $pid) still running; sent SIGTERM once, not waiting" >&2
      return 142
    fi
    sleep 0.1
  done
  wait "$pid"
}

# wait_for <seconds> <cmd...>: true as soon as cmd succeeds, false after the time is up.
wait_for() {
  local end=$((SECONDS + $1))
  shift
  while ! "$@"; do
    [ "$SECONDS" -lt "$end" ] && sleep 0.2 || return 1
  done
}

# app_type <pid>: the activation type Launch Services reports for a process
# ("Foreground", "UIElement", "BackgroundOnly"), empty when it can't tell.
app_type() {
  local asn
  asn=$(lsappinfo find "pid=$1" 2>/dev/null | head -n 1)
  [ -n "$asn" ] || return 0
  lsappinfo info -only applicationType "$asn" 2>/dev/null | sed -n 's/.*type="\([A-Za-z]*\)".*/\1/p' | head -n 1
}

# has_type <pid> <type>
has_type() { [ "$(app_type "$1")" = "$2" ]; }

# log_has <fixed text...>: the App's log contains a line with every given text.
log_has() {
  [ -f "$APP_LOG" ] || return 1
  local text
  while IFS= read -r line; do
    local all=1
    for text in "$@"; do
      case $line in *"$text"*) ;; *) all=0 ;; esac
    done
    [ "$all" = 1 ] && return 0
  done <"$APP_LOG"
  return 1
}

# fingerprint: the real App state folder (listing, modes, mtimes, sizes), its
# log and the login plist, as text; "absent" for what doesn't exist. Reads
# metadata only, never contents (the folder names the user's images), except the
# plist's hash.
fingerprint() {
  local state="$HOME/Library/Application Support/chonkfs/app"
  local log="$HOME/Library/Logs/chonkfs/app.log"
  local plist="$HOME/Library/LaunchAgents/dev.izzat.chonkfs.login.plist"
  echo "state:"
  if [ -e "$state" ]; then find "$state" -exec stat -f '%N %p %m %z' {} + | sort; else echo absent; fi
  echo "log:"
  if [ -e "$log" ]; then stat -f '%N %p %m %z' "$log"; else echo absent; fi
  echo "login plist:"
  if [ -e "$plist" ]; then shasum -a 256 "$plist"; else echo absent; fi
}

# registered_count <app>: lines of the Launch Services dump that name the bundle.
registered_count() {
  local dump="$SMOKE/lsdump.txt"
  "$LSREGISTER" -dump >"$dump" 2>/dev/null || return 1
  # grep -c prints 0 and exits 1 for no match; the dump itself failing is the error above.
  grep -cF -- "$1" "$dump" || true
}

# app_pid: the pid of the running chonkfs-app of this bundle, empty when none.
app_pid() {
  pgrep -x chonkfs-app | head -n 1
}

# bundle_children: processes running the bundle's own CLI.
bundle_children() {
  pgrep -f "^$APP/Contents/MacOS/chonkfs( |\$)" 2>/dev/null
}

APP=""
SMOKE=""
APP_LOG=""
APP_PID=""
BOUNDED_OUT=""
BEFORE=""
LAUNCHED=0
CLEANUP_DONE=0
STATUS=0

# cleanup: runs on every exit. Ends the App with SIGTERM if it is still up,
# unregisters the bundle, restores an installed copy's registration, checks the
# real files and removes the smoke folder. A failure here makes the run fail.
cleanup() {
  [ "$CLEANUP_DONE" = 0 ] || return 0
  CLEANUP_DONE=1
  local bad=0 installed="$HOME/Applications/chonkfs.app" after n
  trap - EXIT

  if [ -n "$APP_PID" ] && kill -0 "$APP_PID" 2>/dev/null; then
    kill -TERM "$APP_PID" 2>/dev/null
    wait_for "$EXIT_WAIT" bash -c "! kill -0 $APP_PID 2>/dev/null" || {
      echo "smoke: cleanup: pid $APP_PID didn't end after SIGTERM; not escalating" >&2
      bad=1
    }
  fi

  if [ "$LAUNCHED" = 1 ] && [ -n "$APP" ]; then
    "$LSREGISTER" -u "$APP" 2>/dev/null
    n=$(registered_count "$APP") || n=unknown
    if [ "$n" = 0 ]; then
      ok "cleanup: $APP is unregistered (dump count 0)"
    else
      echo "smoke: cleanup: dump count for $APP is $n after lsregister -u" >&2
      bad=1
    fi
    if [ -d "$installed" ]; then
      "$LSREGISTER" -f "$installed" && note "cleanup: re-registered $installed"
    fi
  fi

  if [ -n "$BEFORE" ]; then
    after=$(fingerprint)
    if [ "$after" = "$BEFORE" ]; then
      ok "cleanup: your App state folder, app.log and login plist are unchanged"
    else
      echo "smoke: cleanup: your real App files changed during the run:" >&2
      diff <(echo "$BEFORE") <(echo "$after") >&2
      bad=1
    fi
  fi

  # Only the folder this script made.
  case $SMOKE in
    */chonkfs-smoke.*) [ -d "$SMOKE" ] && rm -rf "$SMOKE" ;;
  esac
  [ "$bad" = 0 ] || STATUS=1
  if [ "$STATUS" = 0 ]; then note "PASS"; else note "FAILED"; fi
  exit "$STATUS"
}

main() {
  case "${1:-}" in
    -h | --help)
      usage
      return 0
      ;;
  esac
  local here root
  here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  root=$(cd "$here/../.." && pwd)
  APP=${1:-$root/target/chonkfs.app}
  [ -d "$APP" ] || fail "no $APP; run apps/desktop/bundle.sh first"
  APP=$(cd "$APP" && pwd -P)
  [ -x "$APP/Contents/MacOS/chonkfs-app" ] || fail "$APP has no Contents/MacOS/chonkfs-app"

  # Refuse first: nothing is created or changed while an App is up.
  if [ -n "$(app_pid)" ]; then
    fail "a chonkfs-app is already running (pid $(app_pid)); quit it first"
  fi

  SMOKE=$(mktemp -d "${TMPDIR:-/tmp}/chonkfs-smoke.XXXXXX") || fail "can't make the smoke folder"
  SMOKE=$(cd "$SMOKE" && pwd -P)
  BOUNDED_OUT="$SMOKE/last.out"
  APP_LOG="$SMOKE/Library/Logs/chonkfs/app.log"
  trap 'STATUS=1; cleanup' EXIT
  trap 'echo "smoke: interrupted" >&2; STATUS=1; exit 1' INT TERM

  # Instrument check: Finder must read as Foreground, or the type checks mean nothing.
  local finder
  finder=$(pgrep -x Finder | head -n 1)
  [ -n "$finder" ] || fail "no Finder process: is this a logged-in GUI session?"
  has_type "$finder" Foreground || fail "lsappinfo doesn't read Finder (pid $finder) as Foreground (got '$(app_type "$finder")')"
  ok "instrument: lsappinfo reads Finder as Foreground"

  BEFORE=$(fingerprint)
  note "real state recorded ($(echo "$BEFORE" | wc -l | tr -d ' ') lines); smoke HOME is $SMOKE"

  # The image the third step opens: made by the bundled CLI under the smoke HOME.
  # It creates a file and mounts nothing.
  HOME=$SMOKE bounded 30 "$APP/Contents/MacOS/chonkfs" create -- "$SMOKE/new.chonk" ||
    fail "chonkfs create failed: $(head -c 300 "$BOUNDED_OUT")"
  [ -s "$SMOKE/new.chonk" ] || fail "no image at $SMOKE/new.chonk"

  # Step 1: launch in login mode.
  note "step 1: launch with --login (a menu bar icon appears)"
  LAUNCHED=1
  bounded 20 open --env "HOME=$SMOKE" -a "$APP" --args --login ||
    fail "open failed: $(head -c 300 "$BOUNDED_OUT")"
  wait_for "$STEP_WAIT" bash -c 'pgrep -x chonkfs-app >/dev/null' || fail "step 1: no chonkfs-app process after ${STEP_WAIT}s"
  APP_PID=$(app_pid)
  wait_for "$STEP_WAIT" log_has "starting" "login=true" || fail "step 1: the log never says it started in login mode ($APP_LOG)"
  wait_for "$STEP_WAIT" log_has "tray placed" || fail "step 1: the log never says the tray was placed"
  wait_for "$STEP_WAIT" log_has "running" "login=true" || fail "step 1: the log never says it is running"
  sleep 2 # a window that was going to open would have by now
  log_has "window shown" && fail "step 1: a window opened in login mode"
  wait_for "$STEP_WAIT" has_type "$APP_PID" UIElement || fail "step 1: type is '$(app_type "$APP_PID")', not UIElement"
  ok "step 1: login mode, tray placed, no window, UIElement (pid $APP_PID)"

  # Step 2: reopen.
  note "step 2: reopen (the window takes the front: don't type)"
  bounded 20 open -a "$APP" || fail "open (reopen) failed: $(head -c 300 "$BOUNDED_OUT")"
  wait_for "$STEP_WAIT" log_has "reopen" || fail "step 2: the log never says reopen"
  wait_for "$STEP_WAIT" log_has "window shown" || fail "step 2: the log never says the window was shown"
  wait_for "$STEP_WAIT" has_type "$APP_PID" Foreground || fail "step 2: type is '$(app_type "$APP_PID")', not Foreground"
  ok "step 2: reopen, window shown, Foreground"

  # Step 3: open a document.
  note "step 3: open $SMOKE/new.chonk with the App"
  bounded 20 open -a "$APP" "$SMOKE/new.chonk" || fail "open (document) failed: $(head -c 300 "$BOUNDED_OUT")"
  wait_for "$STEP_WAIT" log_has "open documents" "$SMOKE/new.chonk" || fail "step 3: the log never shows the open of $SMOKE/new.chonk"
  wait_for "$STEP_WAIT" log_has "sheet shown" "$SMOKE/new.chonk" || fail "step 3: the log never shows the mount sheet for the image"
  ok "step 3: odoc with the image path, sheet shown"

  # Step 4: SIGTERM (D50: the App has no handler; it serves no mount).
  note "step 4: SIGTERM to pid $APP_PID"
  kill -TERM "$APP_PID" || fail "step 4: can't signal pid $APP_PID"
  wait_for "$EXIT_WAIT" bash -c "! kill -0 $APP_PID 2>/dev/null" || fail "step 4: pid $APP_PID still up ${EXIT_WAIT}s after SIGTERM"
  APP_PID=""
  wait_for "$EXIT_WAIT" bash -c "[ -z \"\$(pgrep -f '^$APP/Contents/MacOS/chonkfs( |\$)')\" ]" ||
    fail "step 4: a child of the bundle's CLI is still running: $(bundle_children | head -n 3 | tr '\n' ' ')"
  ok "step 4: ended on SIGTERM within ${EXIT_WAIT}s, no child left"

  # Before cleanup unregisters it, the bundle must be in the dump, or the
  # count of 0 afterwards proves nothing.
  local n
  n=$(registered_count "$APP") || fail "lsregister -dump failed"
  [ "$n" -gt 0 ] || fail "the Launch Services dump doesn't list $APP after the run (instrument or registration broken)"
  ok "launch services lists the bundle before cleanup (dump count $n)"

  STATUS=0
  cleanup
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
