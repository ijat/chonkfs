"""Tests of the release scripts that need no network (auto-update plan step 5).

    python3 -B -m unittest discover -s scripts/tests -v
"""

import importlib.util
import io
import os
import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parent.parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / file)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def make_input(staging, out, epoch="1700000000"):
    env = dict(os.environ, SOURCE_DATE_EPOCH=epoch)
    return subprocess.run(
        [sys.executable, "-I", "-B", str(SCRIPTS / "make-build-input.py"), str(staging), str(out)],
        env=env,
        capture_output=True,
        text=True,
    )


class MakeBuildInput(unittest.TestCase):
    def stage(self, root):
        (root / "tree").mkdir()
        (root / "tree" / "chonkfs").write_bytes(b"exe")
        (root / "tree" / "chonkfs").chmod(0o755)
        (root / "tree" / "data").write_bytes(b"d")
        (root / "BUILD-INFO.txt").write_text("format=1\n")

    def test_the_archive_is_reproducible_and_keeps_the_exec_bit(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b = pathlib.Path(tmp, "a"), pathlib.Path(tmp, "b")
            a.mkdir()
            b.mkdir()
            self.stage(a)
            self.stage(b)
            os.utime(b / "tree" / "chonkfs", (5, 5))  # another time stamp, same content
            out_a, out_b = pathlib.Path(tmp, "a.tgz"), pathlib.Path(tmp, "b.tgz")
            self.assertEqual(make_input(a, out_a).returncode, 0)
            self.assertEqual(make_input(b, out_b).returncode, 0)
            self.assertEqual(out_a.read_bytes(), out_b.read_bytes())
            with tarfile.open(out_a) as tar:
                names = [m.name for m in tar.getmembers()]
                self.assertEqual(names, sorted(names))
                self.assertEqual(tar.getmember("tree/chonkfs").mode, 0o755)
                self.assertEqual(tar.getmember("tree/data").mode, 0o644)
                self.assertTrue(all(m.uid == 0 and m.mtime == 1700000000 for m in tar.getmembers()))

    def test_it_refuses_what_a_build_input_must_not_hold(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp, "s")
            root.mkdir()
            self.stage(root)
            # No time stamp: refused.
            out = pathlib.Path(tmp, "o.tgz")
            env = {k: v for k, v in os.environ.items() if k != "SOURCE_DATE_EPOCH"}
            r = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPTS / "make-build-input.py"), str(root), str(out)],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(r.returncode, 0)
            self.assertFalse(out.exists())
            # A hard link: refused.
            os.link(root / "tree" / "data", root / "tree" / "again")
            r = make_input(root, out)
            self.assertNotEqual(r.returncode, 0)
            self.assertIn("hard link", r.stderr)
            os.remove(root / "tree" / "again")
            # No BUILD-INFO.txt: refused.
            os.remove(root / "BUILD-INFO.txt")
            self.assertNotEqual(make_input(root, out).returncode, 0)


class PublishRelease(unittest.TestCase):
    def test_it_wants_exactly_the_windows_build_input_of_the_version(self):
        pr = load("publish_release", "publish-release.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "windows").mkdir()
            (root / "windows" / "chonkfs-0.8.0-windows-x64-build.zip").write_bytes(b"b")
            (root / "notes.md").write_text("v{version}")
            version, notes, assets = pr.prepare("v0.8.0", str(root), str(root / "notes.md"))
            self.assertEqual(version, "0.8.0")
            self.assertEqual(notes, "v0.8.0")
            self.assertEqual(
                [a[0] for a in assets],
                ["chonkfs-0.8.0-windows-x64-build.zip", "chonkfs-0.8.0-windows-x64-build.zip.sha256"],
            )
            # Another name, another version, a second file or a Linux input are not accepted.
            win = root / "windows" / "chonkfs-0.8.0-windows-x64-build.zip"
            win.rename(root / "windows" / "chonkfs-0.8.0-windows-x64.zip")
            with self.assertRaises(pr.Failure):
                pr.prepare("v0.8.0", str(root), str(root / "notes.md"))
            (root / "windows" / "chonkfs-0.8.0-windows-x64.zip").rename(win)
            (root / "windows" / "chonkfs-0.7.0-windows-x64-build.zip").write_bytes(b"c")
            with self.assertRaises(pr.Failure):
                pr.prepare("v0.8.0", str(root), str(root / "notes.md"))
            with self.assertRaises(pr.Failure):
                pr.prepare("v0.8", str(root), str(root / "notes.md"))

    def test_the_release_is_a_draft_named_for_chonkfs_and_a_prerelease_for_an_rc(self):
        pr = load("publish_release", "publish-release.py")
        sent = []

        def send(method, url, headers, data):
            sent.append((method, url, data))
            return 200, b'{"id": 7}'

        github = pr.GitHub("o/r", "token", send)
        github.create_draft("v0.8.0-rc.1", "0.8.0-rc.1", "notes")
        github.create_draft("v0.8.0", "0.8.0", "notes")
        import json

        rc, stable = (json.loads(call[2]) for call in sent)
        self.assertEqual((rc["draft"], rc["prerelease"], rc["name"]), (True, True, "chonkfs 0.8.0-rc.1"))
        self.assertEqual((stable["draft"], stable["prerelease"]), (True, False))


class ReleaseNotes(unittest.TestCase):
    """Every version that can be tagged has user-facing notes, and the release workflow reads them."""

    REPO = SCRIPTS.parent

    def workspace_version(self):
        import tomllib

        with open(self.REPO / "Cargo.toml", "rb") as handle:
            return tomllib.load(handle)["workspace"]["package"]["version"]

    def test_the_workspace_version_has_notes_that_name_the_installers(self):
        notes = self.REPO / "packaging" / "release-notes" / (self.workspace_version() + ".md")
        self.assertTrue(notes.is_file(), "%s is missing" % notes)
        text = notes.read_text(encoding="utf-8")
        self.assertTrue(text.strip(), "%s is empty" % notes)
        # publish-release.py puts the tag's version into these, an rc's included.
        for name in ("chonkfs-{version}-windows-x64-setup.exe", "chonkfs-{version}-macos-arm64-setup.dmg"):
            self.assertIn(name, text)
        # An agent document is not in the repository, so a link to one would be dead.
        for private in ("DECISIONS.md", "STATE.md", "CLAUDE.md"):
            self.assertNotIn(private, text)

    def test_the_release_workflow_checks_and_publishes_the_notes_file(self):
        text = (self.REPO / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
        # The verify job checks the file (the check itself, not a comment about it); the publish job
        # hands it to publish-release.py.
        self.assertIn('notes="packaging/release-notes/$version.md"', text)
        self.assertIn('if [ ! -s "$notes" ]', text)
        self.assertIn('publish-release.py "$TAG" dist "packaging/release-notes/', text)
        self.assertNotIn("<<'NOTES'", text)


if __name__ == "__main__":
    unittest.main()
