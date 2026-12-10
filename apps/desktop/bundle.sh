#!/usr/bin/env bash
# Builds, assembles and ad-hoc signs chonkfs.app; installs or removes it.
#
#   apps/desktop/bundle.sh              build target/chonkfs.app (writes nothing outside target/)
#   apps/desktop/bundle.sh --unsigned   build target/lunepack/chonkfs.app with no signature: the
#                                       input of scripts/package-macos.sh, which lets lunepack
#                                       place its runtime and then signs inner code first
#   apps/desktop/bundle.sh --install    copy it to ~/Applications/chonkfs.app and register it
#   apps/desktop/bundle.sh --uninstall  unregister and delete that copy and the login item's plist
#   apps/desktop/bundle.sh --help
#
# The bundle carries the App (`chonkfs-app`) and the CLI it drives (`chonkfs`)
# in Contents/MacOS, the icon, NOTICE and the license texts in Resources. The
# build is the normal release profile (never `panic = "abort"`, D10) with
# CHONKFS_REQUIRE_FUSE=1: a missing libfuse3 is then a build error, not a stub.
# `--unsigned` makes the same bundle, builds with `--locked` (a release input
# must match the committed Cargo.lock) and never calls `codesign`.
#
# Neither --install nor --uninstall touches a mount: they never run `chonkfs`.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)

BUNDLE_ID=dev.izzat.chonkfs.app
TYPE_ID=dev.izzat.chonkfs.image
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
INSTALLED="$HOME/Applications/chonkfs.app"
LOGIN_PLIST="$HOME/Library/LaunchAgents/dev.izzat.chonkfs.login.plist"
STATE_DIR="$HOME/Library/Application Support/chonkfs/app"

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed -e '/^set -euo/d' -e 's/^# \{0,1\}//'
}

die() {
  echo "bundle.sh: $*" >&2
  exit 1
}

# bundle_id <app>: the CFBundleIdentifier of an app bundle, empty when it has none.
bundle_id() {
  plutil -extract CFBundleIdentifier raw -o - -- "$1/Contents/Info.plist" 2>/dev/null || true
}

# require_chonkfs_app <dir>: refuses a directory that isn't a chonkfs.app bundle,
# so --install and --uninstall never replace or delete somebody else's folder.
require_chonkfs_app() {
  [ "$(bundle_id "$1")" = "$BUNDLE_ID" ] || die "$1 exists but isn't a chonkfs.app bundle; not touching it"
}

# refuse_while_running: the installed App's executable can't be replaced while it runs.
refuse_while_running() {
  if pgrep -f "$INSTALLED/Contents/MacOS/chonkfs-app" >/dev/null 2>&1; then
    die "the installed chonkfs-app is running; quit chonkfs first (its menu bar item has Quit; mounts stay mounted)"
  fi
}

install_app() {
  local app=$1
  [ -d "$app" ] || die "no $app; run apps/desktop/bundle.sh first"
  refuse_while_running
  mkdir -p "$HOME/Applications"
  if [ -e "$INSTALLED" ]; then
    require_chonkfs_app "$INSTALLED"
    rm -rf "$INSTALLED"
  fi
  # ditto keeps the signature and the bundle's metadata intact.
  ditto "$app" "$INSTALLED"
  "$LSREGISTER" -f "$INSTALLED"
  echo "installed $INSTALLED"
}

uninstall_app() {
  refuse_while_running
  if [ -e "$INSTALLED" ]; then
    require_chonkfs_app "$INSTALLED"
    "$LSREGISTER" -u "$INSTALLED"
    rm -rf "$INSTALLED"
    echo "removed $INSTALLED"
  else
    echo "no $INSTALLED"
  fi
  if [ -e "$LOGIN_PLIST" ]; then
    rm -f "$LOGIN_PLIST"
    echo "removed $LOGIN_PLIST"
  fi
  echo "left in place: the App's state in $STATE_DIR (your images and settings) and mounts"
}

# write_plist <file> <version>
write_plist() {
  cat >"$1" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>chonkfs-app</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>chonkfs</string>
  <key>CFBundleDisplayName</key><string>chonkfs</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$2</string>
  <key>CFBundleVersion</key><string>$2</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>27.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleDocumentTypes</key>
  <array>
    <dict>
      <key>CFBundleTypeName</key><string>chonkfs image</string>
      <key>CFBundleTypeRole</key><string>Viewer</string>
      <key>LSHandlerRank</key><string>Owner</string>
      <key>LSItemContentTypes</key>
      <array><string>$TYPE_ID</string></array>
    </dict>
  </array>
  <key>UTExportedTypeDeclarations</key>
  <array>
    <dict>
      <key>UTTypeIdentifier</key><string>$TYPE_ID</string>
      <key>UTTypeDescription</key><string>chonkfs image</string>
      <key>UTTypeConformsTo</key>
      <array><string>public.data</string></array>
      <key>UTTypeTagSpecification</key>
      <dict>
        <key>public.filename-extension</key>
        <array><string>chonk</string></array>
      </dict>
    </dict>
  </array>
</dict>
</plist>
PLIST
}

# make_icns <source.jpg> <out.icns> <workdir>: the 16-1024 px set with @2x
# variants through sips, packed by iconutil.
make_icns() {
  local src=$1 out=$2 work=$3 set size px
  set="$work/AppIcon.iconset"
  rm -rf "$set"
  mkdir -p "$set"
  for size in 16 32 128 256 512; do
    sips -s format png -z "$size" "$size" "$src" --out "$set/icon_${size}x${size}.png" >/dev/null
    px=$((size * 2))
    sips -s format png -z "$px" "$px" "$src" --out "$set/icon_${size}x${size}@2x.png" >/dev/null
  done
  iconutil -c icns -o "$out" "$set"
}

build() {
  local unsigned=${1:-}
  command -v jq >/dev/null || die "jq is needed (it ships with macOS 15 and later)"
  cd "$ROOT"
  local meta target version app work
  meta=$(cargo metadata --no-deps --format-version 1)
  target=$(jq -r '.target_directory' <<<"$meta")
  version=$(jq -r '.packages[] | select(.name == "chonkfs-app") | .version' <<<"$meta")
  [ -n "$target" ] && [ -n "$version" ] || die "cargo metadata gave no target directory or version"

  # A release input builds only from the committed Cargo.lock (as the Windows input does):
  # a stale lock then fails here instead of being re-resolved silently.
  if [ "$unsigned" = unsigned ]; then
    CHONKFS_REQUIRE_FUSE=1 cargo build --locked --release -p chonkfs-cli -p chonkfs-app
  else
    CHONKFS_REQUIRE_FUSE=1 cargo build --release -p chonkfs-cli -p chonkfs-app
  fi

  if [ "$unsigned" = unsigned ]; then
    app="$target/lunepack/chonkfs.app"
  else
    app="$target/chonkfs.app"
  fi
  work="$target/chonkfs-bundle-work"
  rm -rf "$app" "$work"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/licenses" "$work"

  cp "$target/release/chonkfs-app" "$app/Contents/MacOS/chonkfs-app"
  cp "$target/release/chonkfs" "$app/Contents/MacOS/chonkfs"
  write_plist "$app/Contents/Info.plist" "$version"
  plutil -lint "$app/Contents/Info.plist"

  make_icns "$ROOT/branding/mascot.jpg" "$app/Contents/Resources/AppIcon.icns" "$work"
  cp "$ROOT/NOTICE" "$app/Contents/Resources/NOTICE"
  cp "$ROOT"/apps/desktop/assets/licenses/*.txt "$ROOT/LICENSE-APACHE" "$ROOT/LICENSE-MIT" \
    "$app/Contents/Resources/licenses/"
  rm -rf "$work"

  if [ "$unsigned" = unsigned ]; then
    echo "built $app (version $version, unsigned)"
    return
  fi
  # Ad hoc: no Developer ID. The helper first, then the bundle (which seals the rest).
  codesign --force -s - "$app/Contents/MacOS/chonkfs"
  codesign --force -s - "$app"
  codesign --verify --strict "$app"
  echo "built $app (version $version)"
}

case "${1:-}" in
  "") build ;;
  --unsigned) build unsigned ;;
  --install)
    command -v jq >/dev/null || die "jq is needed (it ships with macOS 15 and later)"
    install_app "$(cd "$ROOT" && cargo metadata --no-deps --format-version 1 | jq -r '.target_directory')/chonkfs.app"
    ;;
  --uninstall) uninstall_app ;;
  -h | --help) usage ;;
  *) die "unknown argument '$1' (see --help)" ;;
esac
