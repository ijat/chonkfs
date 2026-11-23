#!/bin/bash
# Makes the three spike images on the Mac with the real CLI (D3). Run from anywhere:
#   make-images.sh <out-dir> [path-to-chonkfs]
# The out dir must be a scratch dir outside the repo; existing images are never overwritten.
#   plain.chonk  default (case-insensitive), a few ordinary files
#   cs.chonk     --case-sensitive, empty
#   names.chonk  the name zoo for probe rows N1 and X1, under /names
set -euo pipefail
out=${1:?usage: make-images.sh <out-dir> [chonkfs]}
here=$(cd "$(dirname "$0")" && pwd)
bin=${2:-$here/../../target/debug/chonkfs}
[ -x "$bin" ] || { echo "no chonkfs binary at $bin (cargo build -p chonkfs-cli)" >&2; exit 1; }
mkdir -p "$out"
for f in plain.chonk cs.chonk names.chonk; do
    [ ! -e "$out/$f" ] || { echo "$out/$f exists; refusing to overwrite" >&2; exit 1; }
done
src=$(mktemp -d "$out/names-src.XXXXXX")
trap 'rm -rf "$src"' EXIT

# The name zoo, built with Python so every byte is exact (NFC/NFD, 255-byte names).
python3 - "$src" <<'PY'
import os, sys, unicodedata
root = os.path.join(sys.argv[1], "names")
os.mkdir(root)
def mk(rel, data=b"x\n"):
    p = os.path.join(root.encode(), rel if isinstance(rel, bytes) else rel.encode())
    with open(p, "wb") as f:
        f.write(data)
    return p
for name in ["a:b", "q?", "s*", "lt<", "gt>", "pipe|", 'quo"te', "back\\slash",
             "trail.", "trail ", "CON", "nul.txt", "aux", "plain.txt"]:
    mk(name, ("content of %s\n" % name).encode())
os.mkdir(os.path.join(root, "nfc"))
os.mkdir(os.path.join(root, "nfd"))
mk("nfc/" + unicodedata.normalize("NFC", "é") + ".txt", b"nfc\n")
mk("nfd/" + unicodedata.normalize("NFD", "é") + ".txt", b"nfd\n")
mk("a" * 255, b"255 ascii\n")
mk("€" * 85, b"85 x 3 bytes\n")
mk("target.txt", b"link target\n")
os.symlink("target.txt", os.path.join(root, "link-to-target"))
mk("hl-a", b"hard link\n")
os.link(os.path.join(root, "hl-a"), os.path.join(root, "hl-b"))
mk("xattr.txt", b"has xattr user.k\n")
os.mkdir(os.path.join(root, "dir"))
mk("dir/inner.txt", b"inner\n")
mk("hello.txt", b"hello\n")
PY
xattr -w user.k v "$src/names/xattr.txt"

"$bin" create "$out/plain.chonk"
"$bin" create "$out/cs.chonk" --case-sensitive
"$bin" create "$out/names.chonk"
"$bin" import "$out/names.chonk" "$src/names"
for f in plain.chonk cs.chonk names.chonk; do
    "$bin" check "$out/$f" >/dev/null && echo "$f: check ok"
done
