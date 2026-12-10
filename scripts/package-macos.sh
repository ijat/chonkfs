#!/usr/bin/env bash
# Build the macOS build input for a release tag and attach it to the tag's draft release. There is
# no macOS runner (the mount layer needs macFUSE), so this runs on the owner's Mac after
# .github/workflows/release.yml made the draft.
#
#   scripts/package-macos.sh <tag> [--no-upload]
#   scripts/package-macos.sh --local-test <config> [--out <dir>]
#
# The build input is not a user download: it is chonkfs.app assembled for lunepack (its runtime,
# update config and update window's helper app placed in the bundle) and ad-hoc signed inner code
# first, in a tar.gz with a BUILD-INFO.txt. The publish job packs it into the signed update feed
# and the macOS installer. No Developer ID and no notarization (arm64 macOS will not run code with
# no signature at all).
#
# The App and the CLI come from apps/desktop/bundle.sh --unsigned, which builds with
# CHONKFS_REQUIRE_FUSE=1: a missing macFUSE is a build error, and this script also refuses a CLI
# that does not link libfuse3 (the real mount adapter, never the stub).
#
# --local-test (M4's own check; never uploads, never needs a tag or a clean tree) takes a WORK
# config with a throwaway root made outside the repository (`release-pack.py local-config`), uses
# the workspace version and the stable channel, and refuses to run under GitHub Actions.
#
# Output: target/package-macos/ (the input is chonkfs-<version>-macos-arm64-build.tar.gz), or the
# --out directory. Builds the lunepack runtime, UI and CLI from the pinned source
# (scripts/build-lunepack.sh). Needs gh, logged in, unless --no-upload or --local-test.
set -euo pipefail

die() { echo "package-macos: $*" >&2; exit 1; }

usage="usage: scripts/package-macos.sh <tag> [--no-upload] | --local-test <config> [--out <dir>]"
no_upload=0
tag=""
local_config=""
out_arg=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --no-upload) no_upload=1 ;;
    --local-test) [ "$#" -ge 2 ] || die "$usage"; local_config="$2"; shift ;;
    --out) [ "$#" -ge 2 ] || die "$usage"; out_arg="$2"; shift ;;
    -*) die "unknown option: $1" ;;
    *) [ -z "$tag" ] || die "more than one tag given"; tag="$1" ;;
  esac
  shift
done
if [ -n "$local_config" ]; then
  [ -z "$tag" ] || die "--local-test takes no tag"
  no_upload=1
else
  [ -n "$tag" ] || die "$usage"
  [ -z "$out_arg" ] || die "--out is for --local-test"
fi
[ "$(uname -s)" = "Darwin" ] || die "this packages the macOS app; run it on macOS"
[ "$(uname -m)" = "arm64" ] || die "only arm64 is packaged; this host is $(uname -m)"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

cargo_version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)"
[[ "$cargo_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "cannot read the workspace version"

if [ -n "$local_config" ]; then
  # The config's root and the signers are checked by release-pack.py: a work config outside the
  # repository, never under GitHub Actions.
  python3 -I scripts/release-pack.py check-root --local-test --config "$local_config" \
    || die "$local_config is not a usable local-test config"
  config="$local_config"
  asset_version="$cargo_version"
else
  # No release ships without the owner's root: refuse before anything is built.
  python3 -I scripts/release-pack.py check-root --config packaging/lunepack.toml \
    || die "the committed config has no usable root"
  config=packaging/lunepack.toml

  # The same rule as the verify job of release.yml.
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]] \
    || die "tag $tag is not v<major>.<minor>.<patch> or v<major>.<minor>.<patch>-rc.<N>"
  asset_version="${tag#v}"
  version="${asset_version%%-rc.*}"
  [ "$version" = "$cargo_version" ] || die "tag $tag does not match the workspace version '$cargo_version'"
  [ -z "$(git status --porcelain)" ] || die "the working tree is not clean"
  tag_commit="$(git rev-parse --verify --quiet "refs/tags/$tag^{commit}")" || die "no local tag $tag"
  [ "$(git rev-parse HEAD)" = "$tag_commit" ] || die "HEAD is not the commit of $tag"

  if [ "$no_upload" = 0 ]; then
    is_draft="$(gh release view "$tag" --json isDraft --jq .isDraft)" || die "no release found for $tag"
    [ "$is_draft" = "true" ] || die "the release for $tag is not a draft; not changing it"
  fi
fi

# The App and the CLI beside it, unsigned: lunepack places its runtime and update config first.
apps/desktop/bundle.sh --unsigned
bundle=target/lunepack/chonkfs.app
[ -d "$bundle" ] || die "bundle.sh --unsigned left no $bundle"
# The real mount adapter links libfuse3; the stub (a build without macFUSE) does not.
linked="$(otool -L "$bundle/Contents/MacOS/chonkfs")"
grep -q 'libfuse3' <<< "$linked" || die "the CLI does not link libfuse3: this is the stub adapter, not a release"

if [ -n "$out_arg" ]; then
  case "$out_arg" in /*) out="$out_arg" ;; *) out="$PWD/$out_arg" ;; esac
  # A directory the caller names is never removed: it must not exist yet.
  [ ! -e "$out" ] || die "$out exists; give a new --out directory"
else
  out=target/package-macos
  rm -rf "$out"
fi
app="$out/input/chonkfs.app"
mkdir -p "$out/input"
ditto "$bundle" "$app"
plutil -lint "$app/Contents/Info.plist"

# lunepack's runtime, update window UI and CLI, built from the pinned source.
scripts/build-lunepack.sh macos-aarch64 "$out/lunepack"
lunepack_rev="$(cat "$out/lunepack/lunepack-rev.txt")"

# The same time stamp for every pack of this tag: a rerun gives the same bytes (lunepack's
# determinism rule), and the publish job reads it from BUILD-INFO.txt.
SOURCE_DATE_EPOCH="$(git log -1 --format=%ct HEAD)"
[[ "$SOURCE_DATE_EPOCH" =~ ^[0-9]+$ ]] || die "cannot read the commit time of HEAD"
export SOURCE_DATE_EPOCH

# The channel is baked into the bundle's update config, and a signed bundle must be packed with
# exactly the config that assembled it: a release candidate (beta feed only) says beta.
case "$asset_version" in *-rc.*) channel=beta ;; *) channel=stable ;; esac

# Assemble (lunepack places its runtime, update config and helper app in the bundle), then sign
# inner code first: a signature seals what is inside it, so the outer bundle goes last. The pack
# of this signed tree (done by the publish job) needs no codesign tool.
stage="$out/stage"
tree="$stage/tree"
mkdir -p "$stage"
"$out/lunepack/lunepack" pack --input "$app" --version "$asset_version" --target macos-aarch64 \
  --runtime "$out/lunepack/lunepack-runtime" --ui "$out/lunepack/lunepack-ui" \
  --assemble "$tree" --config "$config" --channel "$channel"
helper="$tree/Contents/Helpers/lunepack-update.app"
codesign --force --sign - "$tree/Contents/MacOS/lunepack-runtime"
codesign --force --sign - "$helper/Contents/MacOS/lunepack-ui"
codesign --force --sign - "$helper"
codesign --force --sign - "$tree/Contents/MacOS/chonkfs"
codesign --force --sign - "$tree/Contents/MacOS/chonkfs-app"
codesign --force --sign - "$tree"
codesign --verify --deep --strict "$tree"

cat > "$stage/BUILD-INFO.txt" <<INFO
format=1
version=$asset_version
target=macos-aarch64
config=packaging/lunepack.toml
channel=$channel
entry=Contents/MacOS/chonkfs-app
tree=tree
runtime=tree/Contents/MacOS/lunepack-runtime
ui=tree/Contents/Helpers/lunepack-update.app/Contents/MacOS/lunepack-ui
lunepack_rev=$lunepack_rev
source_date_epoch=$SOURCE_DATE_EPOCH
INFO

zip_name="chonkfs-$asset_version-macos-arm64-build.tar.gz"
python3 -I scripts/make-build-input.py "$stage" "$out/$zip_name"
(cd "$out" && shasum -a 256 "$zip_name" > "$zip_name.sha256")
echo "package-macos: $out/$zip_name"

if [ "$no_upload" = 0 ]; then
  gh release upload "$tag" "$out/$zip_name" "$out/$zip_name.sha256"
  echo "package-macos: attached to the draft of $tag"
fi
