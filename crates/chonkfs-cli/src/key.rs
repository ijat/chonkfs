//! The ways into an encrypted image: `chonkfs key list|add|remove`, what
//! `unlock-info` answers, and the making of a new key file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_crypt::{
    Flush, KeyFile, Label, MAX_LABEL_LEN, NewKeys, RecoveryCode, Slot, SlotId, SlotKind, Unlock,
    unlock,
};
use chonkfs_registry::entry::{self as registry, Entry, Liveness};
use chonkfs_registry::unlock::{UnlockInfo, WayKind};
use chonkfs_store::{FileBacking, MAX_KEY_SLOTS, OpenOptions, Store, StoreError};

use crate::check::plain;
use crate::platform;
use crate::status::unix;
use crate::unlock::{self as unlocking, Look, UnlockArgs, Wiped, key_needed, way_name};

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
        Look::Locked(_) => Err(key_needed(image)),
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
    let (added, code) = change_slots(image, &way, |store| {
        // Before a key file is made for it.
        if store.slots()?.len() >= MAX_KEY_SLOTS {
            bail!("a volume has at most {MAX_KEY_SLOTS} ways in: remove one first");
        }
        let mut code = None;
        let (new_way, label) = match (&new.new_key_file, &new.from_key_file) {
            (Some(path), _) => (
                Unlock::KeyFile(make_key_file(path, image)?),
                file_label(path)?,
            ),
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
        Ok(((id, new_way.kind()), code))
    })?;
    let (id, kind) = added;
    crate::out!("added     {} {id} to {}", way_name(kind), image.display());
    if let Some(code) = code {
        print_code(code.expose_secret())?;
    }
    Ok(0)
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
    let removed = change_slots(image, &way, |store| {
        let header = store.header()?;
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
                return Ok(targets);
            }
            return Err(anyhow!(
                "no way into {} matches {}: see `chonkfs key list`",
                image.display(),
                which.display()
            ));
        }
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
    Ok(0)
}

/// The hidden `chonkfs unlock-info IMAGE`: what opening it takes, from the
/// header alone.
pub(crate) fn unlock_info(image: &Path) -> Result<u8> {
    // Saved keys are not in this version: nothing is saved and nothing can be.
    let cannot_save = |why: &str| Some(why.to_owned());
    let info = match unlocking::look(&UnlockArgs::default(), image)? {
        Look::Unreadable(why) => bail!(why),
        Look::Plain => UnlockInfo {
            encrypted: false,
            ways: Vec::new(),
            saved_key: false,
            cannot_save: cannot_save("the volume is not encrypted"),
        },
        Look::Locked(header) | Look::Open { header, .. } => UnlockInfo {
            encrypted: true,
            ways: header.slots().iter().map(|s| way_kind(s.kind())).collect(),
            saved_key: false,
            cannot_save: cannot_save("this version of chonkfs can't save keys"),
        },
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

/// Makes a new key file at `path` for `image`, durably, and tells its user
/// what they should know about the place.
pub(crate) fn make_key_file(path: &Path, image: &Path) -> Result<KeyFile> {
    if let Some(mountpoint) = mount_holding(path, image, &registry::list()?) {
        bail!(
            "{} is inside the volume mounted at {}: a key file there is locked in with \
             what it opens",
            path.display(),
            mountpoint.display()
        );
    }
    let key = KeyFile::generate()?;
    let ui = crate::ui::ui();
    if key.create(path)? == Flush::Plain {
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
    if folder_id(path).is_some_and(|key| Some(key) == folder_id(image)) {
        ui.warning(format_args!(
            "the key file is in the image's own folder: whoever copies the folder can open \
             the volume, so keep it somewhere else"
        ));
    }
    Ok(key)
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
        let image = base.join("v.chonk");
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
