//! The ways into an encrypted image: `chonkfs key list|add|remove|save|forget`,
//! what `unlock-info` answers, and the making of a new key file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_crypt::{
    Flush, KeyFile, Label, MAX_LABEL_LEN, NewKeys, RecoveryCode, SavedSecret, Slot, SlotId,
    SlotKind, Unlock, unlock,
};
use chonkfs_registry::entry::{self as registry, Entry, Liveness};
use chonkfs_registry::unlock::{UnlockInfo, WayKind};
use chonkfs_store::{FileBacking, MAX_KEY_SLOTS, OpenOptions, Store, StoreError};

use crate::check::plain;
use crate::platform;
use crate::saved::{Saved, saved_slots};
use crate::status::unix;
use crate::unlock::{self as unlocking, Look, UnlockArgs, Wiped, way_name};

/// The new way into a volume that `key add` adds.
#[derive(Debug, Clone, clap::Args)]
#[group(required = true, multiple = false)]
pub(crate) struct NewWayArgs {
    /// Make a new key file here and add it
    #[arg(long, value_name = "PATH")]
    new_key_file: Option<PathBuf>,
    /// Add an existing chonkfs key file, so that it opens this volume too
    #[arg(long, value_name = "PATH")]
    from_key_file: Option<PathBuf>,
    /// Make a new recovery code, printed once, and add it
    #[arg(long)]
    new_recovery_code: bool,
}

/// What `remove` says about what it can't undo.
const REMOVED_NOTE: &str = "note      a copy of this image made before now, or an older state \
     of the file, still opens with what was removed; to lock it out for good, decrypt the \
     volume and encrypt it again";

/// `chonkfs key list IMAGE`: the kinds and number of the ways in; with a key,
/// which is which.
pub(crate) fn list(image: &Path, args: &UnlockArgs) -> Result<u8> {
    let (header, keys) = match unlocking::look(args, image)? {
        Look::Unreadable(why) => bail!(why),
        Look::Plain => {
            crate::out!("image     {}", image.display());
            crate::out!("encrypted no: there is no key to list");
            return Ok(0);
        }
        Look::Locked(header) => (header, None),
        Look::Open {
            header, unlocked, ..
        } => (header, Some(unlocked.keys)),
    };
    let slots = header.slots();
    crate::out!("image     {}", image.display());
    let Some(keys) = keys else {
        crate::out!("ways      {}: {}", slots.len(), counted(slots));
        crate::step!("give --key-file PATH or --recovery-code to see which is which");
        return Ok(0);
    };
    crate::out!("ways      {}", slots.len());
    let uuid = header.header().image_uuid;
    for slot in slots {
        // A kind this build doesn't know has no label it can read.
        let label = keys.slot_label(&uuid, slot).ok();
        let (date, text) = label.as_ref().map_or_else(
            || ("-".to_owned(), "-".to_owned()),
            |l| (date(l.created()), plain(l.text())),
        );
        crate::out!(
            "  {}  {:<13}  {date}  {text}",
            slot.id(),
            way_name(slot.kind())
        );
    }
    Ok(0)
}

/// "2 key files, 1 recovery code".
fn counted(slots: &[Slot]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for slot in slots {
        let name = way_name(slot.kind());
        match counts.iter_mut().find(|(n, _)| *n == name) {
            Some((_, n)) => *n += 1,
            None => counts.push((name, 1)),
        }
    }
    counts
        .iter()
        .map(|(name, n)| format!("{n} {name}{}", if *n == 1 { "" } else { "s" }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The key a change of the ways in is made with.
fn key_to_change(image: &Path, args: &UnlockArgs) -> Result<Unlock> {
    match unlocking::look(args, image)? {
        Look::Unreadable(why) => bail!(why),
        Look::Plain => bail!("{} is not encrypted: it has no keys", image.display()),
        Look::Locked(header) => unlocking::from_saved(args, image, &header),
        Look::Open { way, .. } => Ok(way),
    }
}

/// Opens `image` for a change of its key slots alone, runs `change`, and
/// closes it without clearing a mark that it was not closed cleanly.
fn change_slots<T>(
    image: &Path,
    way: &Unlock,
    change: impl FnOnce(&Store) -> Result<T>,
) -> Result<T> {
    let backing = FileBacking::open(image, true)
        .with_context(|| format!("can't open {} for writing", image.display()))?;
    let opts = OpenOptions {
        writable: true,
        rollback: 0,
    };
    let (store, _) = Store::open_with(backing, opts, way)
        .with_context(|| format!("can't open {}", image.display()))?;
    let done = change(&store);
    let closed = store.close_keeping_state();
    let done = done?;
    closed?;
    Ok(done)
}

/// `chonkfs key add IMAGE`.
pub(crate) fn add(image: &Path, new: &NewWayArgs, args: &UnlockArgs) -> Result<u8> {
    let way = key_to_change(image, args)?;
    let mut made = None;
    let changed = change_slots(image, &way, |store| {
        // Before a key file is made for it.
        if store.slots()?.len() >= MAX_KEY_SLOTS {
            bail!("a volume has at most {MAX_KEY_SLOTS} ways in: remove one first");
        }
        let mut code = None;
        let (new_way, label) = match (&new.new_key_file, &new.from_key_file) {
            (Some(path), _) => {
                let key = make_key_file(path, image)?;
                made = Some(path);
                (Unlock::KeyFile(key), file_label(path)?)
            }
            (None, Some(path)) => (
                Unlock::KeyFile(unlocking::read_key_file(path)?),
                file_label(path)?,
            ),
            (None, None) => {
                let new = RecoveryCode::generate()?;
                code = Some(new.to_text());
                (Unlock::RecoveryCode(new), code_label()?)
            }
        };
        let keys = store.keys().context("the volume has no keys")?;
        let slot = keys.new_slot(&store.header()?.image_uuid, &new_way, &label)?;
        let id = slot.id();
        store.edit_slots(|slots| slots.push(slot))?;
        Ok((id, new_way.kind(), code))
    });
    let (id, kind, code) = changed.map_err(|e| match made {
        Some(path) => with_kept_key_file(e, path),
        None => e,
    })?;
    crate::out!("added     {} {id} to {}", way_name(kind), image.display());
    if let Some(code) = code {
        print_code(code.expose_secret())?;
    }
    Ok(0)
}

/// `error` of an addition that came after the key file at `path` was made. The
/// file is kept: the image may hold its slot all the same, if only the last
/// flush failed.
fn with_kept_key_file(error: anyhow::Error, path: &Path) -> anyhow::Error {
    error.context(format!(
        "the key file {} was made and is kept, but don't count on it to open the volume yet \
         (--from-key-file adds it next time; `key list` shows what opens the volume)",
        path.display()
    ))
}

/// The slot id `which` names, if it is one: 16 hexadecimal digits.
fn slot_id(which: &Path) -> Option<SlotId> {
    let text = which.to_str()?;
    if text.len() != 16 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(SlotId(u64::from_str_radix(text, 16).ok()?.to_be_bytes()))
}

/// `chonkfs key remove IMAGE WHICH`: a slot id from `key list`, or the key
/// file to take out.
pub(crate) fn remove(image: &Path, which: &Path, args: &UnlockArgs) -> Result<u8> {
    let way = key_to_change(image, args)?;
    let removed_file = match slot_id(which) {
        Some(_) => None,
        None => Some(Unlock::KeyFile(unlocking::read_key_file(which)?)),
    };
    let mut volume = [0; 16];
    // The slots whose key a computer may hold.
    let mut saved = Vec::new();
    let removed = change_slots(image, &way, |store| {
        let header = store.header()?;
        volume = header.image_uuid;
        let crypt_id = header
            .encryption_info()?
            .context("the volume has no keys")?
            .crypt_id;
        let targets: Vec<SlotId> = store
            .slots()?
            .iter()
            .filter(|slot| match &removed_file {
                Some(file) => {
                    let one = std::slice::from_ref(*slot);
                    unlock(one, &header.image_uuid, &crypt_id, file).is_ok()
                }
                None => Some(slot.id()) == slot_id(which),
            })
            .map(Slot::id)
            .collect();
        if targets.is_empty() {
            // A removal cut short is finished by asking again.
            let outdated = StoreError::OutdatedSlots.to_string();
            if store
                .header_copies()?
                .iter()
                .any(|(_, copy)| copy.as_ref().err() == Some(&outdated))
            {
                store.edit_slots(|_| {})?;
                // Its kind is gone with it: a missing item is no failure.
                saved.extend(slot_id(which));
                return Ok(targets);
            }
            return Err(anyhow!(
                "no way into {} matches {}: see `chonkfs key list`",
                image.display(),
                which.display()
            ));
        }
        saved = saved_slots(&store.slots()?);
        saved.retain(|id| targets.contains(id));
        store.edit_slots(|slots| slots.retain(|s| !targets.contains(&s.id())))?;
        Ok(targets)
    })?;
    if removed.is_empty() {
        crate::out!(
            "finished an earlier change of the keys of {}",
            image.display()
        );
    }
    for id in removed {
        crate::out!("removed   {id} from {}", image.display());
    }
    crate::out!("{REMOVED_NOTE}");
    forget_items(args.prompt_window, &volume, &saved);
    Ok(0)
}

/// Removes this computer's items of `slots` after the slots are gone; one that
/// can't be is a warning.
pub(crate) fn forget_items(window: Option<u64>, volume: &[u8; 16], slots: &[SlotId]) {
    if slots.is_empty() {
        return;
    }
    for why in Saved::open(window).forget(volume, slots) {
        crate::ui::ui().warning(format_args!("{why}"));
    }
}

/// Refuses a save before anything is changed, where this computer couldn't ask
/// before using the key.
pub(crate) fn check_can_save(saved: &Saved) -> Result<()> {
    saved
        .can_save()
        .map_err(|e| anyhow!("can't save a key on this computer: {e}"))
}

/// Gives the volume of `image`, opened with `way`, a new way in whose secret
/// this computer keeps: the item is stored first, then the slot is written, and
/// a failure of that removes the item again.
pub(crate) fn keep_on_this_computer(saved: &Saved, image: &Path, way: &Unlock) -> Result<()> {
    change_slots(image, way, |store| {
        if store.slots()?.len() >= MAX_KEY_SLOTS {
            bail!("a volume has at most {MAX_KEY_SLOTS} ways in: remove one first");
        }
        let keys = store.keys().context("the volume has no keys")?;
        let volume = store.header()?.image_uuid;
        let secret = SavedSecret::generate()?;
        let kept = SavedSecret::from_bytes(secret.expose_secret())?;
        let label = Label::new(
            format!("saved on this computer ({})", std::env::consts::OS),
            unix(SystemTime::now()),
        )?;
        let slot = keys.new_slot(&volume, &Unlock::Saved(secret), &label)?;
        saved.store_then_write(&volume, slot.id(), kept, || -> Result<()> {
            Ok(store.edit_slots(|slots| slots.push(slot))?)
        })
    })
}

/// `--save-key` of a volume that was just encrypted: opened with its key file
/// like any other. The volume exists whatever becomes of this, so a failure is
/// a warning.
pub(crate) fn save_new_volume(saved: &Saved, image: &Path, key_file: &Path) {
    let done = unlocking::read_key_file(key_file)
        .and_then(|key| keep_on_this_computer(saved, image, &Unlock::KeyFile(key)));
    match done {
        Ok(()) => crate::step!("saved a key for {} on this computer", image.display()),
        Err(e) => crate::ui::ui().warning(format_args!(
            "{} is encrypted, but no key was saved on this computer ({e:#}); \
             `chonkfs key save` tries again",
            image.display()
        )),
    }
}

/// `chonkfs key save IMAGE`.
pub(crate) fn save(image: &Path, args: &UnlockArgs) -> Result<u8> {
    let (header, way) = match unlocking::look(args, image)? {
        Look::Unreadable(why) => bail!(why),
        Look::Plain => bail!("{} is not encrypted: it has no keys", image.display()),
        Look::Locked(header) => (header, None),
        Look::Open { header, way, .. } => (header, Some(way)),
    };
    let saved = Saved::open(args.prompt_window);
    let volume = header.header().image_uuid;
    if !saved
        .here(&volume, &saved_slots(header.slots()))?
        .is_empty()
    {
        crate::out!(
            "a key of {} is saved on this computer already (`chonkfs key forget` removes it)",
            image.display()
        );
        return Ok(0);
    }
    check_can_save(&saved)?;
    let way = match way {
        Some(way) => way,
        None => return Err(unlocking::key_needed(image)),
    };
    keep_on_this_computer(&saved, image, &way)?;
    crate::out!(
        "saved     a key for {} on this computer; the key file and recovery code still open it",
        image.display()
    );
    Ok(0)
}

/// `chonkfs key forget IMAGE`: takes this computer's saved key out of the
/// volume, then out of the computer's store.
pub(crate) fn forget(image: &Path, args: &UnlockArgs) -> Result<u8> {
    let (header, way) = match unlocking::look(args, image)? {
        Look::Unreadable(why) => bail!(why),
        Look::Plain => bail!("{} is not encrypted: it has no keys", image.display()),
        Look::Locked(header) => (header, None),
        Look::Open { header, way, .. } => (header, Some(way)),
    };
    let volume = header.header().image_uuid;
    let here = Saved::open(args.prompt_window).here(&volume, &saved_slots(header.slots()))?;
    if here.is_empty() {
        crate::out!("no key of {} is saved on this computer", image.display());
        return Ok(0);
    }
    let way = match way {
        Some(way) => way,
        None => unlocking::from_saved(args, image, &header)?,
    };
    change_slots(image, &way, |store| {
        Ok(store.edit_slots(|slots| slots.retain(|s| !here.contains(&s.id())))?)
    })?;
    forget_items(args.prompt_window, &volume, &here);
    crate::out!(
        "forgot    the key of {} saved on this computer; its key files and recovery code still \
         open it",
        image.display()
    );
    Ok(0)
}

/// The hidden `chonkfs unlock-info IMAGE`: what opening it takes, from the
/// header alone, and what this computer holds for it. Shows no dialog.
pub(crate) fn unlock_info(image: &Path) -> Result<u8> {
    let info = match unlocking::look(&UnlockArgs::default(), image)? {
        Look::Unreadable(why) => bail!(why),
        // Whether this computer could keep a key for it, once it is encrypted.
        Look::Plain => UnlockInfo {
            encrypted: false,
            ways: Vec::new(),
            saved_key: false,
            cannot_save: Saved::open(None).can_save().err().map(|e| e.to_string()),
        },
        Look::Locked(header) | Look::Open { header, .. } => {
            let (saved_key, cannot_save) = Saved::open(None)
                .describe(&header.header().image_uuid, &saved_slots(header.slots()));
            UnlockInfo {
                encrypted: true,
                ways: header.slots().iter().map(|s| way_kind(s.kind())).collect(),
                saved_key,
                cannot_save,
            }
        }
    };
    // The answer itself, whatever `-q` says: an app reads it.
    std::io::stdout()
        .lock()
        .write_all(info.encode()?.as_bytes())?;
    Ok(0)
}

fn way_kind(kind: SlotKind) -> WayKind {
    match kind {
        SlotKind::KEY_FILE => WayKind::KeyFile,
        SlotKind::RECOVERY_CODE => WayKind::RecoveryCode,
        SlotKind::PASSWORD => WayKind::Password,
        SlotKind::SAVED => WayKind::SavedKey,
        _ => WayKind::Other,
    }
}

/// Makes a new key file at `path` for `image`: [`check_key_place`], then
/// [`create_key_file`].
pub(crate) fn make_key_file(path: &Path, image: &Path) -> Result<KeyFile> {
    check_key_place(path, image)?;
    create_key_file(path, image)
}

/// Refuses a place for a key file of `image` where it could never be reached.
pub(crate) fn check_key_place(path: &Path, image: &Path) -> Result<()> {
    if let Some(mountpoint) = mount_holding(path, image, &registry::list()?) {
        bail!(
            "{} is inside the volume mounted at {}: a key file there is locked in with \
             what it opens",
            path.display(),
            mountpoint.display()
        );
    }
    Ok(())
}

/// Creates the key file `path` for `image`, durably, and tells its user what
/// they should know about the place. A failure leaves no file, or names it.
pub(crate) fn create_key_file(path: &Path, image: &Path) -> Result<KeyFile> {
    let key = KeyFile::generate()?;
    let ui = crate::ui::ui();
    if key.create(path, platform::create_private)? == Flush::Plain {
        ui.warning(format_args!(
            "the volume holding {} has no full flush: the key file is written, but pulling \
             the drive or losing power right now may lose it",
            path.display()
        ));
    }
    if matches!(platform::keeps_permissions(path), Ok(false)) {
        ui.warning(format_args!(
            "the volume holding {} keeps no file permissions (FAT, exFAT): anyone who can \
             reach it can read the key",
            path.display()
        ));
    }
    let nfs4 = matches!(platform::keeps_nfs4_lists(path), Ok(true));
    if let Some(warning) = server_list_warning(nfs4, path) {
        ui.warning(format_args!("{warning}"));
    }
    if folder_id(path).is_some_and(|key| Some(key) == folder_id(image)) {
        ui.warning(format_args!(
            "the key file is in the image's own folder: whoever copies the folder can open \
             the volume, so keep it somewhere else"
        ));
    }
    Ok(key)
}

/// What to tell of the new key file `path` if its file system keeps NFSv4 access
/// lists: what the folder hands down stays on the file, whatever its mode says.
fn server_list_warning(nfs4: bool, path: &Path) -> Option<String> {
    nfs4.then(|| {
        format!(
            "{} is on a file system with NFSv4 access lists: the list its folder hands down may \
             let others read the key; check the file's access list, or keep the key file on a \
             local disk",
            path.display()
        )
    })
}

/// The identity of the folder holding `path`.
fn folder_id(path: &Path) -> Option<platform::FileId> {
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    file_id(folder)
}

fn file_id(path: &Path) -> Option<platform::FileId> {
    let meta = fs::metadata(path).ok()?;
    Some(platform::identity(path, &meta).ok()?.id)
}

/// The mount point of a mounted volume of `image` that `key` lies in. The
/// text of the paths decides first, so that a dead mount is never touched.
fn mount_holding(key: &Path, image: &Path, entries: &[(Entry, Liveness)]) -> Option<PathBuf> {
    let image = registry::normalize(image).ok()?;
    let key = std::path::absolute(key).ok()?;
    let mut ours = entries
        .iter()
        .filter(|(entry, _)| registry::same_path(&entry.image, &image));
    ours.find_map(|(entry, liveness)| {
        let mountpoint = &entry.mountpoint;
        let named = key
            .ancestors()
            .skip(1)
            .any(|a| registry::same_path(a, mountpoint));
        // Another spelling, or a symlink into the volume: only asked of a
        // volume whose daemon is alive to answer.
        let inside = named
            || (*liveness == Liveness::Alive
                && file_id(mountpoint).is_some_and(|mount| {
                    key.ancestors().skip(1).any(|a| file_id(a) == Some(mount))
                }));
        inside.then(|| mountpoint.clone())
    })
}

/// The label of a key file's slot: its file name, cut to what fits.
pub(crate) fn file_label(path: &Path) -> Result<Label> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let end = (0..=name.len().min(MAX_LABEL_LEN))
        .rev()
        .find(|&i| name.is_char_boundary(i))
        .unwrap_or(0);
    Ok(Label::new(&name[..end], unix(SystemTime::now()))?)
}

/// The label of a recovery code's slot.
fn code_label() -> Result<Label> {
    Ok(Label::new("recovery code", unix(SystemTime::now()))?)
}

/// Gives `keys` a new recovery code; returns its text, for the one time it is
/// shown.
pub(crate) fn add_recovery_code(keys: &mut NewKeys) -> Result<Wiped> {
    let new = RecoveryCode::generate()?;
    let text = Wiped(new.to_text().expose_secret().to_vec());
    keys.add(Unlock::RecoveryCode(new), code_label()?);
    Ok(text)
}

/// Prints a new recovery code, the one time it is shown, `-q` or not.
pub(crate) fn print_code(code: &[u8]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "recovery code, shown only now: write it down or keep it in a password manager, \
         apart from this computer"
    )?;
    out.write_all(b"    ")?;
    out.write_all(code)?;
    out.write_all(b"\n")?;
    out.flush().context("can't print the recovery code")
}

/// `YYYY-MM-DD` (UTC) of a unix time.
fn date(unix_secs: u64) -> String {
    // Days since 0000-03-01, in 400-year eras (Howard Hinnant's method).
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(0) + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_key_file_where_a_server_keeps_the_access_list_is_warned_about() {
        let key = Path::new("/share/v.key");
        assert_eq!(server_list_warning(false, key), None);
        let said = server_list_warning(true, key).unwrap();
        for part in [
            "/share/v.key is on a file system with NFSv4 access lists",
            "may let others read the key",
            "check the file's access list",
            "on a local disk",
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
    }

    #[test]
    fn dates_read_as_the_calendar_has_them() {
        for (secs, want) in [
            (0, "1970-01-01"),
            (951_782_400, "2000-02-29"),
            (951_868_800, "2000-03-01"),
            (1_798_070_400, "2026-12-24"),
            (4_102_444_799, "2099-12-31"),
        ] {
            assert_eq!(date(secs), want, "{secs}");
        }
    }

    #[test]
    fn a_slot_id_is_16_hex_digits_and_anything_else_is_a_file() {
        let id = slot_id(Path::new("00ff10aB00000001")).unwrap();
        assert_eq!(id.to_string(), "00ff10ab00000001");
        for path in [
            "00ff10ab0000000",
            "00ff10ab000000011",
            "./00ff10ab00000001",
            "+0ff10ab00000001",
        ] {
            assert_eq!(slot_id(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn a_failed_addition_says_what_became_of_the_new_key_file() {
        let said = format!(
            "{:#}",
            with_kept_key_file(anyhow!("disk gone"), Path::new("/k/new.key"))
        );
        for needle in [
            "/k/new.key was made and is kept",
            "--from-key-file",
            "disk gone",
        ] {
            assert!(said.contains(needle), "{said}");
        }
    }

    #[test]
    fn a_long_file_name_is_cut_between_characters() {
        let name = "é".repeat(40);
        let label = file_label(&PathBuf::from(format!("/k/{name}"))).unwrap();
        assert_eq!(label.text(), "é".repeat(MAX_LABEL_LEN / 2));
    }

    #[test]
    fn only_the_mounted_volume_of_this_image_holds_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (mount, other) = (base.join("mount"), base.join("other"));
        fs::create_dir(&mount).unwrap();
        fs::create_dir(&other).unwrap();
        // Spelled as `mount` writes it: without Windows' `\\?\` prefix.
        let image = registry::normalize(&base.join("v.chonk")).unwrap();
        let entry = |image: &Path, at: &Path, live| {
            let entry = Entry::new(image.to_owned(), at.to_owned(), "0".into(), false, 0).unwrap();
            (entry, live)
        };
        for live in [Liveness::Alive, Liveness::Gone] {
            let entries = [entry(&image, &mount, live)];
            let held = |key: &Path| mount_holding(key, &image, &entries);
            assert_eq!(held(&mount.join("k")), Some(mount.clone()), "{live:?}");
            assert_eq!(held(&mount.join("new-folder/k")), Some(mount.clone()));
            assert_eq!(held(&other.join("k")), None);
            assert_eq!(held(&base.join("k")), None);
        }
        // Another image's volume is not this one's business.
        let entries = [entry(&base.join("w.chonk"), &mount, Liveness::Alive)];
        assert_eq!(mount_holding(&mount.join("k"), &image, &entries), None);
    }
}
