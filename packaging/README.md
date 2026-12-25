# Packaging and updates

chonkfs installs through [lunepack](https://github.com/lune-rs/lunepack) setup files: a Windows
setup `.exe` and a macOS installer `.dmg`. This page is for the person who builds and publishes them:
what an installer installs, how to build test installers on your own machine, how a release reaches
users, and the owner's one-time setup.

Publishing is lunepack's standard flow, `lunepack publish`; **lunepack's `docs/PUBLISHING.md` is the
flow's reference** (the job split, the tokens and their permissions, the environments, rerun and
recovery, the rules for agents) and its `docs/CLI.md` "Publishing" has the commands. This page gives
chonkfs's values and the few things that are chonkfs's own. lunepack is pre-release and chonkfs pins one
revision (the `lunepack` line of the root `Cargo.toml`, also read by `scripts/build-lunepack.sh` and
`.ps1`); the docs at that revision are the reference:
<https://github.com/lune-rs/lunepack/tree/9019a99f4011cf8d5489519b241181648e4e273d/docs>

**Status: nothing here has been published.** The workflows are committed inert (every job needs the
repository variable `PUBLISH_READY` to be `true`, and it is not set), `packaging/lunepack.toml` has no
`[root]` yet, and the installers made so far are test installers signed with a throwaway key that no
installed copy would accept an update from.

## What an installer installs

Per user, no administrator rights, no network at install time. Neither installer installs the mount
driver: macFUSE (macOS) and Dokany 2 (Windows) are installed by the user, as before; the App says so
when one is missing.

| | Windows (`chonkfs-<version>-windows-x64-setup.exe`) | macOS (`chonkfs-<version>-macos-arm64-setup.dmg`) |
|---|---|---|
| The App | `chonkfs-app.exe` | `chonkfs.app` in `~/Applications` |
| The CLI | `chonkfs.exe`, beside the App | `Contents/MacOS/chonkfs`, inside the bundle |
| Where | `%LOCALAPPDATA%\Programs\chonkfs` (launcher stub at its root, versions under `app\<version>`) | `~/Applications/chonkfs.app`; state in `~/Library/Application Support/dev.izzat.chonkfs.app` |
| `.chonk` files | an "Open with" entry for `.chonk` (ProgID plus `OpenWithProgids`; nothing is made the default) | declared by the App's `Info.plist` (type `dev.izzat.chonkfs.image`); not by lunepack |
| Menu entry | a Start menu entry (it carries the App's taskbar id `dev.izzat.chonkfs.app`) | the App is in `~/Applications` (Launchpad, Spotlight) |
| Start at login | works on an installed copy: Settings > Start at login registers the installer's launcher stub, so a login starts the version of the day | works from `~/Applications` (a LaunchAgent) |
| Licences | `licenses\` beside the App, with `licenses\dokany\` (the LGPL and GPL texts and the notice for the Dokany library the mount loads; chonkfs ships none of Dokany) | `Contents/Resources/licenses` |
| Unsigned | no Authenticode certificate: SmartScreen warns on first run | ad-hoc signature only (no Developer ID, no notarization): Gatekeeper asks once (System Settings > Privacy & Security > Open Anyway) |

Uninstall removes what lunepack installed. It does **not** remove the "start at login" entry the App
wrote itself (a `Run` value `dev.izzat.chonkfs.login` on Windows, the LaunchAgent
`dev.izzat.chonkfs.login.plist` on macOS): turn Start at login off in Settings first. The App's
state (your images list and settings) is never removed.

The installed App carries lunepack's runtime and calls its start-up and health-confirm functions
(`apps/desktop/src/lifecycle.rs`); it never checks for an update or touches the network for one yet.

## Where things live

| Piece | Where |
|---|---|
| The one config | `packaging/lunepack.toml`: `app_id` `dev.izzat.chonkfs.app`, `[signers.release]` (the variable `LUNEPACK_RELEASE_KEY`), `[update]` (the feed URL and default channel), `[install]` with `[install.windows]` and `[install.macos]`, the file type, the macOS helper icon, `[codesign.macos]` (ad hoc) and `[publish]` (names only). It holds public keys and names, never a key or a value, and **no `[root]`** until the key ceremony. |
| Icons | `packaging/chonkfs.png` (Windows, 256 px) and `packaging/chonkfs.icns` (the update window's helper app on macOS), both made from `branding/mascot.jpg`. |
| Feed (public) | R2 bucket `izzat-updates`, prefix `chonkfs/`, served at `https://updates.izzat.dev/chonkfs/` (one shared update host for the owner's apps). |
| Publisher state (private) | R2 bucket `izzat-updates-publisher`, key `chonkfs/lunepack-state.json`: lunepack's record of what was last signed. Never public. |
| Trust root | the `[root]` table of `packaging/lunepack.toml`, and nowhere else (no Rust source holds a root key). The private root key stays offline with the owner. |
| Release signing key | the secret `LUNEPACK_RELEASE_KEY` of three GitHub environments (below), never a repository secret; read only by `.github/workflows/publish-updates.yml`. |
| Glue | `scripts/release-pack.py` (standard library only; tests: `python3 -B -m unittest discover -s scripts/tests`): `check-root`, `pack`, `attach`, `dmg`, `drop-artifacts`, and for local tests `local-config` and `pack --local-test`. `scripts/publish-release.py` makes the draft release. Everything that publishes is `lunepack publish`. |
| Build inputs | `scripts/package-windows.ps1` (run by `release.yml`) and `scripts/package-macos.sh` (run on a Mac) build the App and lunepack's runtime for each OS; `scripts/build-lunepack.sh` and `.ps1` build lunepack at the pin; `scripts/make-build-input.py` writes the macOS archive. |
| Apps built here | `apps/desktop/bundle.sh --unsigned` assembles `target/lunepack/chonkfs.app` for `package-macos.sh`; plain `bundle.sh` still builds the ad-hoc signed `target/chonkfs.app` for development. |

`[publish]` holds the names (`docs/CLI.md` "`[publish]`" has the keys): prefix `chonkfs`, store `r2`,
the account id from `R2_ACCOUNT_ID`, the public bucket's token pair from `R2_ACCESS_KEY_ID` /
`R2_SECRET_ACCESS_KEY`, the private bucket's from `R2_PRIVATE_ACCESS_KEY_ID` /
`R2_PRIVATE_SECRET_ACCESS_KEY`, buckets `izzat-updates` and `izzat-updates-publisher`, `keep = 10`,
`deltas = 3`, `feed_days = 90`, channels `stable` and `beta` (a version with a pre-release part goes to
`beta` only), `require_targets` `windows-x86_64` and `macos-aarch64`. There is no Linux installer.

## Build test installers on your own machine

A test installer trusts a throwaway root made on your machine; it exists only to check that the
installers install and run. Everything lives in a work folder **outside the repository** (here
`$WORK`); nothing is uploaded, tagged or published, and the committed config is never touched.

1. Keys and the work config. Build the pinned lunepack CLI (`scripts/build-lunepack.sh macos-aarch64
   <empty dir>`), then in `$WORK`: `lunepack keys gen keys/root` and `lunepack keys gen keys/release`
   (each prints `public:`; save the root's as `keys/root.pub`). Then
   `python3 scripts/release-pack.py local-config --out $WORK/local-lunepack.toml --keys-dir $WORK/keys`
   writes the committed config plus a test `[root]` and file signers (it refuses to write inside the
   repository). Last, make the signed key set the packs start from, with the release directory created
   first: `mkdir -p $WORK/release && lunepack --config $WORK/local-lunepack.toml keys set --release-dir
   $WORK/release --release-key <the release public key> --sign root --not-before <a day ago> --not-after
   <a year ahead> --expires <a year ahead>`.
2. The macOS input, on an arm64 Mac with macFUSE:
   `CHONKFS_REQUIRE_FUSE=1 scripts/package-macos.sh --local-test $WORK/local-lunepack.toml --out $WORK/mac-out`.
   It builds the App and CLI unsigned, refuses a CLI that does not link libfuse3, builds lunepack at
   the pin, assembles, signs inner code first and writes `chonkfs-<version>-macos-arm64-build.tar.gz`.
3. The Windows input, on a Windows machine with MSVC, Rust and Dokany 2 with its development files
   (the `DokanLibrary2` variable, or `-DokanyDir <dir>` holding `include\dokan\*.h`):
   `powershell -File scripts\package-windows.ps1 -OutDir <dir>`. It builds with
   `CHONKFS_REQUIRE_DOKANY=1`, refuses a CLI that is the stub adapter (`-ProveMarker` also builds the
   stub once to show the check can tell them apart), builds lunepack's runtime, stub and UI, and writes
   `chonkfs-<version>-windows-x64-build.zip`. A copy of the tree with no `.git` needs
   `-Epoch <the commit time of HEAD>`, which must equal the macOS input's (`git log -1 --format=%ct`).
4. Put both inputs and their `.sha256` files in one folder and run
   `python3 scripts/release-pack.py pack --local-test --lunepack <the pinned CLI> --config $WORK/local-lunepack.toml --work $WORK/pack-work --inputs-dir <that folder> --keys-json $WORK/release/keys.json`.
   The setup files are in `$WORK/pack-work/setup` (on a Mac the macOS one is the installer `.dmg`).

A test installer stops installing when its key set or release key window ends; make them valid for
months. `--local-test` is refused under GitHub Actions.

## How a release reaches users

1. Push the tag `v<version>` (or `v<version>-rc.<N>`; the version must equal the workspace version in
   the root `Cargo.toml`, see "First release" below). A stable tag must be on `main`, an rc on `main`
   (or `develop`, if that branch exists). `release.yml` verifies the tag, builds the Windows build
   input on `windows-latest` (Dokany's headers cloned at its release tag and checked against the pinned
   commit, `scripts/package-windows.ps1`) and creates a **draft** release holding it
   (`chonkfs-<version>-windows-x64-build.zip` + `.sha256`). These are not user downloads.
2. On a Mac at the tagged commit: `scripts/package-macos.sh <tag>` builds the App and CLI (macFUSE is
   needed, which is why there is no macOS job), assembles and ad-hoc signs the bundle for lunepack and
   attaches `chonkfs-<version>-macos-arm64-build.tar.gz` (+ `.sha256`) to the draft. It refuses until
   `packaging/lunepack.toml` holds the owner's `[root]` (`release-pack.py check-root`).
3. Publish the draft: `gh release edit <tag> --draft=false`. That starts `publish-updates.yml`, which
   follows PUBLISHING.md's job split: `tools-linux` builds the `lunepack` CLI from the pin and reports
   its SHA-256 (no secret); `pack` (environment `release-pack`) takes the build inputs from the
   release, checks each against its `.sha256` and `BUILD-INFO.txt`, and runs `lunepack publish fetch`,
   `pack` (an rc with `--channel beta`) and `setup`; **`push` (environment `release-push`) waits for the
   owner's approval**, then runs `lunepack publish push` (a dry run first); `attach` (no environment)
   attaches the setup files and deletes the `*-build.*` inputs. Every job that holds a secret checks
   the CLI against the `tools-linux` hash first and builds nothing. After `attach`, `tools-macos` and
   `dmg` (GitHub-hosted `macos-15`, no secret) build the macOS installer `.dmg` from the published
   release with `scripts/package-macos-dmg.sh <tag>`, which is also the manual path (a Mac, clean tree
   at the tag, `gh` logged in). `drop-artifacts` then deletes the run's artifacts.
4. A stable tag goes to `stable` and `beta`, an rc to `beta` only. Each channel keeps its newest 10
   versions.

The workflow also runs a weekly `refresh` (Mondays 05:23 UTC, environment `release-refresh`, default
branch only) that re-signs feeds expiring within 30 days. GitHub pauses scheduled workflows of a
repository with no activity for 60 days. By hand: Actions > publish-updates > Run workflow, `mode`
`refresh`, `publish` (from a `v*` tag) or `drop` (with `drop_version`); `dry_run` is on by default.

### First release: 0.5.0

The workspace is at version `0.6.0` (encryption; `[workspace.package] version`, which every crate and the App's
`Info.plist` read), so once this version is merged a `v0.5.0` tag can only go on a commit from before it. v0.4.0 was released before the updater existed, so the first release made through this
pipeline is **v0.5.0**: rehearse it with `v0.5.0-rc.1` (listed in `beta` only), then tag `v0.5.0`.
`release.yml` and `release-pack.py` refuse a tag whose version differs from the workspace's, so a later
release bumps the version first.

Every version needs its release notes in `packaging/release-notes/<version>.md` (an rc uses the notes of
the version it leads to). `release.yml`'s `verify` job fails the tag when the file is missing or empty,
and the draft release's text is that file with `{version}` replaced by the tag's version. The notes are
what users read on the release page, so they say what the installers are, how to get past the unsigned
warnings, and what the version cannot do; `scripts/tests` checks that the workspace version has them.

An installed 0.5.0 cannot update itself: the App does not check for updates yet (see "Beta releases").
A setup file run over an installed copy installs nothing (lunepack's rerun on an installed app, read in its
docs and source at the pin, not run here), so a user moves to the next version by ejecting their volumes,
turning Start at login off, uninstalling and running the new installer; the release notes say so.

## One-time setup (the owner's)

The owner's work, once, on the owner's machine. **An agent does not do any of it and never touches the
keys it makes** (PUBLISHING.md, "Rules for agents"). **Except step 6, nothing below has been run against the real R2
store or a real GitHub environment**: the scripts are tested against a fake `lunepack`, and `pack`,
`setup` and the macOS assemble-and-pack path against the pinned CLI with throwaway keys and a local
feed; `publish push`, the stores and the environments' use by the workflows are untested until the first rc.

Order (the same order the other lunepack apps used; **O** = the owner, **A** = an agent may do it):

1. **O** Build the CLI at the pin and make the keys outside the repository (a folder with mode 700): the
   **root key** (stays offline once the first release works) and the **release key**. See "The key
   ceremony".
2. **O** The root public key into `[root]` of `packaging/lunepack.toml`, one commit. **A** may confirm
   with `python3 scripts/release-pack.py check-root --config packaging/lunepack.toml` (exits 0 only
   with a `[root]`).
3. **O** `keys set` makes `keys.json` (`--release-dir` must already exist; `--not-before` a day in the
   past, because `pack` signs at the tag commit's time). The state file lands beside the config
   (git-ignored): move it offline with the root key.
4. **O** The three R2 tokens, shared by all the owner's apps (R2 scopes a token per bucket, not per
   prefix): **push** (Object Read & Write on both buckets), **refresh-public** (Read & Write on
   `izzat-updates`), **refresh-private** (Read only on `izzat-updates-publisher`). Use the S3 pair (Access
   Key ID and Secret Access Key), not the "token value". A deleted token breaks every app's secrets.
5. **O** `lunepack publish init` with the push token in the owner's own shell (a dry run first).
   Skipped when the prefix is laid out already.
6. **A** (done 2026-12-11) (`gh api`) the three environments with their rules and reviewers **before any secret**
   (GitHub creates a missing environment with no rules when a job names it): `release-pack` (tags `v*`
   only), `release-push` (tags `v*` only; required reviewer: the owner), `release-refresh` (the default
   branch only); a tag ruleset on `refs/tags/v*` (creation, update, deletion; bypass: the repository
   admin role) and a default-branch ruleset (deletion, non-fast-forward). **A** verifies with
   `gh api repos/<repo>/environments`.
7. **O** The secrets of each environment, with `gh secret set` prompting (never `--body`), the key from
   its file:

   | Environment | Secrets |
   |---|---|
   | `release-pack` | `LUNEPACK_RELEASE_KEY` |
   | `release-push` | `LUNEPACK_RELEASE_KEY`, `R2_ACCOUNT_ID`, `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY` (the push token; the workflow gives it to both pairs) |
   | `release-refresh` | `LUNEPACK_RELEASE_KEY`, `R2_ACCOUNT_ID`, `R2_REFRESH_PUBLIC_ACCESS_KEY_ID`, `R2_REFRESH_PUBLIC_SECRET_ACCESS_KEY`, `R2_REFRESH_PRIVATE_ACCESS_KEY_ID`, `R2_REFRESH_PRIVATE_SECRET_ACCESS_KEY` |

   **A** compares the names `gh api repos/<repo>/environments/<env>/secrets` lists with the workflow's
   `secrets.*` (values cannot be read; a swapped refresh pair fails with 403 at the first refresh).
8. **O** Delete any repository-level secret of those names (`gh api repos/<repo>/actions/secrets` must
   be empty).
9. **A** The runner probe (below), then **O** the go-live switch: the repository variable
   `PUBLISH_READY` set to `true` (`gh variable set PUBLISH_READY --body true`). Until it is, a tag, a
   published release or the weekly schedule runs nothing but a notice.
10. **O** A rehearsal with `v0.5.0-rc.1`: tag, build inputs, publish the draft, approve `push`, install the
    rc setup on both OSes, then the stable tag `v0.5.0`. The stable setup does not replace an installed rc:
    uninstall the rc first (Start at login off, then Settings > Apps on Windows, the App to the Trash on
    macOS), then install the stable one. That uninstall-then-install is part of the rehearsal on both OSes.

### The key ceremony

Two kinds of key: the **root key** signs `keys.json` (the list of release keys) and any later root
rotation; it stays offline. The **release key** signs every feed and manifest; it lives in the three
environments' secret. Do it on a machine you trust, not on CI, in a folder outside the repository:

```bash
mkdir -p ceremony/keys ceremony/release && cd ceremony && umask 077   # keys set needs release/ to exist
lunepack keys gen keys/root                    # prints public: <hex>; writes keys/root.key
lunepack keys gen keys/release
```

Put the root public key into `packaging/lunepack.toml` as

```toml
[root]
version = 1
threshold = 1
keys = ["<the root public key>"]
```

then make `keys.json` (the release key's window must START BEFORE the commit of the first tag it
publishes): `lunepack --config packaging/lunepack.toml keys set --release-dir release --release-key
<release public key> --not-before <a day ago> --not-after <two years> --expires <two years> --sign
file:keys/root.key`. Keep `keys/root.key`, the `lunepack-state.json` that lands beside the config and
`release/keys.json` offline and backed up. lunepack's `docs/KEY-CEREMONY.md` covers thresholds, rotating
the root and replacing a release key. Never put a private key, a token or `LUNEPACK_RELEASE_KEY` into a
file of the repository, a log line or an issue. What keeps the release key safe is the job split and the
environments, not hiding a variable: a secret must never share a job with code that is not ours. The key
jobs run only the CLI that `tools-linux` built from the pin (its dependency graph checked first,
hash-checked in every key job) and this repository's Python standard library. Do not add an npm tool, a
downloaded binary or a third-party action to a key job.

### The runner probe, and the 403 risk

Every job runs on a GitHub-hosted runner. Two things are **not verified** and need a throwaway check on
a pushed branch before `PUBLISH_READY` is set:

- **403 from the update host.** A different app of the same owner saw GitHub-hosted runners refused
  with HTTP 403 by `updates.izzat.dev` (suspected: a Cloudflare bot rule; unresolved). `publish fetch`
  in the `pack` job reads the feed the same way. A probe job that runs
  `curl -sS -o /dev/null -w '%{http_code}\n' https://updates.izzat.dev/chonkfs/keys.json` (after `publish
  init` has laid the prefix out; expect 200) shows whether the runner is let in. If it is not, the
  Cloudflare rule is the owner's to change, or the `pack` job must move to a self-hosted runner.
- **Isolation.** Whether one job's files or processes can reach a later job that holds a secret. GitHub
  documents a fresh VM per hosted job; a two-job probe (job 1 leaves a marker file in `$HOME`, `/tmp`
  and the workspace and a background process; job 2 looks) confirms it. (Scan `/proc/[0-9]*/cmdline`:
  the images have no `pgrep`.)

### Hosted Actions and artifacts

CI (`.github/workflows/ci.yml`) runs on the public repository. None of the publish workflows (`release`,
`publish-updates`) has run yet. Artifacts count against GitHub's shared storage (500 MB on Free): the pipeline keeps them 14
days (7 for the build input) and `drop-artifacts` deletes a successful run's. Do not move them to R2:
the no-secret tools job would then need a store token.

## Beta releases

A tag `v<version>-rc.<N>` on a commit of `main` goes through the same flow and is listed in the beta
feed only: copies installed from a beta setup update to it, stable copies never see it. The workspace
version must be `<version>` (the version the rc leads to). A later stable `v<version>` is listed in both
feeds, so beta copies move to it. The App does not check for updates yet, so until it does the
installers are the only way a user gets a version (uninstall the old one first: a setup run over an
installed copy installs nothing).

## When something goes wrong

PUBLISHING.md's "Rerun and recovery" and "When something is refused" are the reference. chonkfs's
specifics:

- **A job failed.** `push` failed part-way or `attach` failed: re-run only the failed job ("Re-run
  failed jobs" of the same run), never with another version. Once `publish push` has written a feed,
  `publish fetch` refuses that version, so a new run cannot rebuild the setup files; the run's artifacts
  are kept 14 days for exactly this. After that window, publish the next version.
- **`dmg` or `tools-macos` failed, or never started.** The release is already published and the update
  feed is unaffected; only the `.dmg` is missing. Re-run the failed job (it stops at once if the `.dmg`
  is already attached), or run `scripts/package-macos-dmg.sh <tag>` on a Mac at the tag. If only one of
  the `.dmg` and its `.sha256` is on the release, delete it by hand first.
- **`push` refused with "the store changed since fetch".** A weekly `refresh` re-signed a feed after the
  `pack` job ran. Nothing was written. Start a new full run from the tag (Run workflow, mode `publish`,
  `dry_run` off).
- **A bad version is live.** Publish a fixed higher version, or take it out: Run workflow from its `v*`
  tag, mode `drop`, `drop_version`, `dry_run` first.
- **The release key leaked, or its window ended.** Replace it with the two moves of lunepack's
  `KEY-CEREMONY.md` section 7 and set the new `LUNEPACK_RELEASE_KEY` in the three environments. The key
  set itself expires at the `--expires` of the ceremony: repeat `keys set` before then.
- **The root key leaked.** Rotate the root (`KEY-CEREMONY.md` section 8) and treat it as an incident.

## Supply chain

- The lunepack runtime and update window ship in every install (about 540 crates, among them the
  luneui-rs toolkit by git). `lunepack pack` places `lunepack-NOTICES.txt` (every licence text of those
  binaries) in every pack, and `release-pack.py pack` fails a pack whose manifest lacks it.
- The App links the `lunepack` crate at the pinned revision (HTTP and TLS stack included, `ring` among
  it); it calls no network function yet. `scripts/build-lunepack.sh` and `.ps1` fail closed before
  building unless every package of the lunepack checkout is from crates.io, the checkout itself, or
  exactly the one luneui-rs commit its UI links; the CLI that signs is built by that script in
  `tools-linux`.
- Bumping the lunepack pin: change the `lunepack` line of the root `Cargo.toml` (one rev; the scripts
  and `release-pack.py` read it from there), rebuild, and rehearse on both OSes: install an older build
  from a setup file, update it through a `file:` feed and force a rollback, before releasing.
- The workflows pin every action to a full commit SHA and use no `pull_request_target`; no text from an
  event is interpolated into a `run:` script.

## Agents never

Run `lunepack publish push`, `refresh`, `drop`, `init` or `keys` against the real store (a dry run
included), start or approve the publish workflow, set `PUBLISH_READY`, read or print a key or token,
edit `[root]`, `keys.json` or a root file, make real keys, or create an environment, secret, variable or
ruleset. Test installers (`--local-test`) with throwaway keys outside the repository are fine.
