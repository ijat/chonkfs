//! Snapshots for the surfaces' renders and tests: fixed states built directly
//! (no clock, no files), so every picture of a state is the same one. [`Fixture`]
//! is for the menu bar surface, [`WindowFixture`] for the main window.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chonkfs_registry::convert::{CODE_LEFT, NEW_ELSEWHERE, NEW_STAYS, UNCLEAR};
use chonkfs_registry::status::Squeeze;

use crate::login;
use crate::model::{
    After, Attention, ConvertKind, ConvertStep, Converting, EjectNote, Lock, Locked, NO_WORD, Row,
    RowState, Secret, Setup, Snapshot, SqueezeView, UnlockInfo, WayKind, menu_of,
};
use crate::mountpoint::TargetKind;
use crate::platform::profile::OsProfile;
use crate::state::images::Totals;
use crate::ui::convert;
use crate::ui::sheet::{Context, Progress, Sheet};
use crate::ui::unlock::{self, Choice};
use crate::ui::{images, window};

/// A state of the menu bar surface worth a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixture {
    /// M1: nothing mounted.
    Nothing,
    /// M2: one mounted.
    One,
    /// M3: five mounted, long names, one without figures, one that saves nothing.
    FiveLongNames,
    /// M4: one mounted and two images that didn't mount at start.
    Attention,
    /// M5: a squeeze running at 42 %.
    Squeezing,
    /// M6: the status file stopped updating.
    Stale,
    /// M7: eight mounted, so the rows scroll.
    Eight,
    /// M8: an eject refused because the volume is busy.
    EjectBusy,
    /// M9: three mounted, one squeeze caught up, one counting down, one held back by use.
    SqueezeTimes,
    /// M10: an encrypted volume mounted and one left locked at start.
    OneLocked,
    /// M11: two left locked at start, with a failed Mount at start too.
    TwoLocked,
}

impl Fixture {
    /// Every fixture, in order.
    pub const ALL: [Fixture; 11] = [
        Fixture::Nothing,
        Fixture::One,
        Fixture::FiveLongNames,
        Fixture::Attention,
        Fixture::Squeezing,
        Fixture::Stale,
        Fixture::Eight,
        Fixture::EjectBusy,
        Fixture::SqueezeTimes,
        Fixture::OneLocked,
        Fixture::TwoLocked,
    ];

    /// A file-name-safe name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Fixture::Nothing => "nothing",
            Fixture::One => "one",
            Fixture::FiveLongNames => "five-long-names",
            Fixture::Attention => "attention",
            Fixture::Squeezing => "squeezing",
            Fixture::Stale => "stale",
            Fixture::Eight => "eight",
            Fixture::EjectBusy => "eject-busy",
            Fixture::SqueezeTimes => "squeeze-times",
            Fixture::OneLocked => "one-locked",
            Fixture::TwoLocked => "two-locked",
        }
    }

    /// The snapshot of the state.
    #[must_use]
    pub fn snapshot(self) -> Snapshot {
        match self {
            Fixture::Nothing => snapshot(Vec::new(), Vec::new()),
            Fixture::One => snapshot(vec![photos(squeeze(Squeeze::Off, None))], Vec::new()),
            Fixture::FiveLongNames => snapshot(five_long_names(), Vec::new()),
            Fixture::Attention => snapshot(
                vec![photos(squeeze(Squeeze::Off, None))],
                vec![Attention::StartFailures { count: 2 }],
            ),
            Fixture::Squeezing => snapshot(
                vec![photos(squeeze(Squeeze::Running, Some((420, 1000))))],
                Vec::new(),
            ),
            Fixture::Stale => {
                let mut row = photos(squeeze(Squeeze::Off, None));
                if let RowState::Mounted { stale, .. } = &mut row.state {
                    *stale = true;
                }
                let image = row.image.clone();
                snapshot(vec![row], vec![Attention::StaleStatus { image }])
            }
            Fixture::Eight => snapshot(
                (1..=8)
                    .map(|n| {
                        mounted(
                            &format!("Volume {n}"),
                            Some((2_000_000_000 * n, 1_000_000_000)),
                            None,
                            None,
                        )
                    })
                    .collect(),
                Vec::new(),
            ),
            Fixture::EjectBusy => {
                let music = mounted(
                    "Music",
                    Some((30_000_000_000, 21_000_000_000)),
                    None,
                    Some(EjectNote::Busy("the volume is in use".into())),
                );
                snapshot(vec![photos(squeeze(Squeeze::Off, None)), music], Vec::new())
            }
            Fixture::SqueezeTimes => snapshot(
                vec![
                    photos(caught_up()),
                    mounted(
                        "Build cache",
                        Some((88_000_000_000, 61_000_000_000)),
                        Some(counting_down()),
                        None,
                    ),
                    mounted(
                        "Datasets",
                        Some((410_000_000_000, 52_000_000_000)),
                        Some(held_back()),
                        None,
                    ),
                ],
                Vec::new(),
            ),
            Fixture::OneLocked => snapshot(
                vec![
                    encrypted_row(photos(squeeze(Squeeze::Off, None))),
                    locked_at_start("Work files"),
                ],
                Vec::new(),
            ),
            Fixture::TwoLocked => snapshot(
                vec![
                    encrypted_row(photos(squeeze(Squeeze::Off, None))),
                    locked_at_start("Work files"),
                    locked_at_start("Taxes"),
                ],
                vec![Attention::StartFailures { count: 1 }],
            ),
        }
    }
}

fn encrypted_row(mut row: Row) -> Row {
    row.encrypted = true;
    row
}

fn locked_state(
    why: Lock,
    info: Option<UnlockInfo>,
    at_start: bool,
    tried: Option<WayKind>,
) -> RowState {
    RowState::Locked(Locked {
        why,
        line: None,
        info,
        open_after: false,
        at_start,
        serial: 1,
        tried,
    })
}

fn locked_at_start(name: &str) -> Row {
    encrypted_row(window_row(
        name,
        locked_state(Lock::NeedsKey, None, true, None),
        None,
        true,
    ))
}

fn snapshot(rows: Vec<Row>, attention: Vec<Attention>) -> Snapshot {
    Snapshot {
        menu: menu_of(&rows),
        rows,
        setup: Setup::Ready,
        login: login::State::Off,
        login_error: None,
        attention,
        default_folder: None,
        letters_in_use: 0,
        can_save: Some(true),
    }
}

fn squeeze(state: Squeeze, progress: Option<(u64, u64)>) -> SqueezeView {
    SqueezeView {
        state,
        phase: progress.map(|_| "pack".to_owned()),
        done: progress.map(|p| p.0),
        total: progress.map(|p| p.1),
        detail: None,
        caught_up: false,
        last_pass_ago_ms: None,
        next_in_ms: None,
        idle_ms: None,
        cfg_idle_ms: None,
    }
}

/// Everything cold enough is squeezed; the last pass ended 3 min ago and the
/// next check is in 2 min.
fn caught_up() -> SqueezeView {
    SqueezeView {
        caught_up: true,
        last_pass_ago_ms: Some(180_000),
        next_in_ms: Some(120_000),
        idle_ms: Some(40_000),
        cfg_idle_ms: Some(30_000),
        ..squeeze(Squeeze::Waiting, None)
    }
}

/// Work is left and the volume is quiet: a pass starts in 18 s. It has run
/// before, 3 min ago.
fn counting_down() -> SqueezeView {
    SqueezeView {
        last_pass_ago_ms: Some(180_000),
        next_in_ms: Some(18_000),
        idle_ms: Some(12_000),
        cfg_idle_ms: Some(30_000),
        ..squeeze(Squeeze::Waiting, None)
    }
}

/// Work is left but files are being used, so the countdown keeps restarting.
fn held_back() -> SqueezeView {
    SqueezeView {
        last_pass_ago_ms: Some(180_000),
        next_in_ms: Some(29_000),
        idle_ms: Some(300),
        cfg_idle_ms: Some(30_000),
        ..squeeze(Squeeze::Waiting, None)
    }
}

/// "Photos 2024": 12.4 GB in a 3.9 GB image.
fn photos(squeeze: SqueezeView) -> Row {
    mounted(
        "Photos 2024",
        Some((12_400_000_000, 3_900_000_000)),
        Some(squeeze),
        None,
    )
}

fn five_long_names() -> Vec<Row> {
    vec![
        mounted(
            "Family archive \u{2013} scanned letters and photographs 1962\u{2013}1998",
            Some((12_400_000_000, 3_900_000_000)),
            None,
            None,
        ),
        mounted(
            "Build cache for the monorepo (nightly)",
            Some((88_000_000_000, 61_000_000_000)),
            Some(counting_down()),
            None,
        ),
        // Already compressed material: it saves nothing.
        mounted("Music", Some((30_000_000_000, 29_900_000_000)), None, None),
        mounted(
            "Old laptop backup 2019-03-14 before the move",
            None,
            None,
            None,
        ),
        mounted(
            "Datasets",
            Some((410_000_000_000, 52_000_000_000)),
            None,
            None,
        ),
    ]
}

/// A mounted row under `/Users/me/chonk/`.
fn mounted(
    name: &str,
    figures: Option<(u64, u64)>,
    squeeze: Option<SqueezeView>,
    eject: Option<EjectNote>,
) -> Row {
    Row {
        image: PathBuf::from(format!("/Users/me/images/{name}.chonk")),
        name: name.to_owned(),
        state: RowState::Mounted {
            at: PathBuf::from(format!("/Users/me/chonk/{name}")),
            figures: figures.map(|(logical_bytes, image_bytes)| Totals {
                logical_bytes,
                image_bytes,
                at: None,
            }),
            squeeze: squeeze.map(Box::new),
            stale: false,
            healed: 0,
            degraded: 0,
            eject,
        },
        location: None,
        default_target: None,
        mount_at_start: false,
        last_used: 0,
        remembered: true,
        encrypted: false,
        key_file: None,
        saved_key: false,
    }
}

// ---- the main window ---------------------------------------------------------------------------

/// A state of the main window worth a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFixture {
    /// W1: no images, setup fine.
    Empty,
    /// W2: no images and the mount tool doesn't start.
    FirstRun,
    /// W3: mounted with a squeeze running, unmounted with last figures, never mounted.
    Three,
    /// W4: a failed Mount at start.
    StartFailed,
    /// W5: an image that didn't respond.
    NoAnswer,
    /// W6: 25 images, so the page scrolls.
    TwentyFive,
    /// W7: long names and paths, a two-line failure.
    LongPaths,
    /// W8: every other row state, one row each.
    States,
    /// W9: W3 with a row's More menu open (the render opens it).
    RowMenu,
    /// W10: W3 and W4's rows at the least window size.
    Narrow,
    /// W11: W3, Settings selected (the render selects it).
    Settings,
    /// W13: every state of an encrypted volume's row.
    Encrypted,
    /// W14: W13 with an encrypted row's More menu open (the render opens it).
    LockedMenu,
    /// W12: W3 on drive letters, as the Windows App draws it: one mounted at
    /// `Z:`, one saved at `Y:`, one with no letter. Not among [`Self::ALL`]:
    /// it is drawn only with the Windows profile ([`Self::for_target`]).
    Letters,
}

impl WindowFixture {
    /// Every fixture, in order.
    pub const ALL: [WindowFixture; 13] = [
        WindowFixture::Empty,
        WindowFixture::FirstRun,
        WindowFixture::Three,
        WindowFixture::StartFailed,
        WindowFixture::NoAnswer,
        WindowFixture::TwentyFive,
        WindowFixture::LongPaths,
        WindowFixture::States,
        WindowFixture::RowMenu,
        WindowFixture::Narrow,
        WindowFixture::Settings,
        WindowFixture::Encrypted,
        WindowFixture::LockedMenu,
    ];

    /// The fixtures drawn where mount points are `target`: [`Self::ALL`], and on
    /// drive letters the ones that only exist there.
    #[must_use]
    pub fn for_target(target: TargetKind) -> Vec<WindowFixture> {
        let mut all = Self::ALL.to_vec();
        if target == TargetKind::DriveLetters {
            all.push(WindowFixture::Letters);
        }
        all
    }

    /// A file-name-safe name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            WindowFixture::Empty => "empty",
            WindowFixture::FirstRun => "first-run",
            WindowFixture::Three => "three",
            WindowFixture::StartFailed => "start-failed",
            WindowFixture::NoAnswer => "no-answer",
            WindowFixture::TwentyFive => "twenty-five",
            WindowFixture::LongPaths => "long-paths",
            WindowFixture::States => "states",
            WindowFixture::RowMenu => "row-menu",
            WindowFixture::Narrow => "narrow",
            WindowFixture::Settings => "settings",
            WindowFixture::Encrypted => "encrypted",
            WindowFixture::LockedMenu => "locked-menu",
            WindowFixture::Letters => "letters",
        }
    }

    /// The window's size for the picture, in logical pixels.
    #[must_use]
    pub fn size(self) -> (f32, f32) {
        match self {
            WindowFixture::Narrow => (760.0, 460.0),
            // Eight rows, one of each state: tall enough that none is scrolled out.
            WindowFixture::States => (900.0, 900.0),
            WindowFixture::Encrypted | WindowFixture::LockedMenu => (900.0, 700.0),
            _ => (900.0, 580.0),
        }
    }

    /// The snapshot of the state. The default folder is `/Users/me/chonk`.
    #[must_use]
    pub fn snapshot(self) -> Snapshot {
        let mut s = match self {
            WindowFixture::Empty | WindowFixture::FirstRun => snapshot(Vec::new(), Vec::new()),
            WindowFixture::Three | WindowFixture::RowMenu | WindowFixture::Settings => {
                snapshot(three(), Vec::new())
            }
            WindowFixture::Letters => snapshot(letters(), Vec::new()),
            WindowFixture::StartFailed => snapshot(
                vec![photos_in_window(), music_failed()],
                vec![Attention::StartFailures { count: 1 }],
            ),
            WindowFixture::NoAnswer => snapshot(
                vec![
                    window_row("Music", RowState::NoAnswer { at_start: true }, None, true),
                    idle("Datasets", None, None, false),
                ],
                vec![Attention::StartFailures { count: 1 }],
            ),
            WindowFixture::TwentyFive => snapshot(twenty_five(), Vec::new()),
            WindowFixture::LongPaths => snapshot(long_paths(), Vec::new()),
            WindowFixture::States => snapshot(states(), Vec::new()),
            WindowFixture::Encrypted | WindowFixture::LockedMenu => {
                snapshot(encrypted_rows(), Vec::new())
            }
            WindowFixture::Narrow => {
                let mut rows = vec![photos_in_window(), music_failed()];
                rows.extend(three().into_iter().skip(1));
                snapshot(rows, vec![Attention::StartFailures { count: 1 }])
            }
        };
        if self == WindowFixture::Letters {
            // C: and Z: are in use (Z: is the mounted image's); there is no
            // default folder on drive letters.
            s.letters_in_use = (1 << 2) | (1 << 25);
        } else {
            s.default_folder = Some(PathBuf::from("/Users/me/chonk"));
        }
        if self == WindowFixture::FirstRun {
            s.setup = Setup::CantStart(
                "dyld[812]: Library not loaded: /usr/local/lib/libfuse3.4.dylib".to_owned(),
            );
        }
        s
    }
}

/// A row of the window's list: the image under `/Users/me/images/`, the
/// default mount point under `/Users/me/chonk/`.
fn window_row(name: &str, state: RowState, location: Option<&str>, start: bool) -> Row {
    Row {
        image: PathBuf::from(format!("/Users/me/images/{name}.chonk")),
        name: name.to_owned(),
        state,
        location: location.map(PathBuf::from),
        default_target: Some(PathBuf::from(format!("/Users/me/chonk/{name}"))),
        mount_at_start: start,
        last_used: 0,
        remembered: true,
        encrypted: false,
        key_file: None,
        saved_key: false,
    }
}

/// A mounted state at the default mount point.
fn mounted_state(
    name: &str,
    figures: Option<(u64, u64)>,
    squeeze: Option<SqueezeView>,
) -> RowState {
    RowState::Mounted {
        at: PathBuf::from(format!("/Users/me/chonk/{name}")),
        figures: figures.map(|(logical_bytes, image_bytes)| Totals {
            logical_bytes,
            image_bytes,
            at: None,
        }),
        squeeze: squeeze.map(Box::new),
        stale: false,
        healed: 0,
        degraded: 0,
        eject: None,
    }
}

/// A not-mounted row with the figures of the last mount, if any.
fn idle(name: &str, last: Option<(u64, u64)>, location: Option<&str>, start: bool) -> Row {
    let last_figures = last.map(|(logical_bytes, image_bytes)| Totals {
        logical_bytes,
        image_bytes,
        at: None,
    });
    window_row(name, RowState::NotMounted { last_figures }, location, start)
}

/// "Photos 2024": 12.4 GB in 3.9 GB, a squeeze at 42 %, Mount at start on.
fn photos_in_window() -> Row {
    window_row(
        "Photos 2024",
        mounted_state(
            "Photos 2024",
            Some((12_400_000_000, 3_900_000_000)),
            Some(squeeze(Squeeze::Running, Some((420, 1000)))),
        ),
        None,
        true,
    )
}

fn music_failed() -> Row {
    window_row(
        "Music",
        RowState::Failed {
            line: "mount point /Users/me/chonk/Music is not empty".to_owned(),
            at_start: true,
        },
        None,
        true,
    )
}

fn three() -> Vec<Row> {
    vec![
        photos_in_window(),
        idle(
            "Old laptop backup",
            Some((31_000_000_000, 10_000_000_000)),
            Some("/Users/me/Mounts/backup"),
            false,
        ),
        idle("Datasets", None, None, false),
    ]
}

/// W3's rows as the Windows App has them: the mounted one at `Z:`, the second
/// saved at `Y:`, the third with no letter (it mounts at a free one), and no
/// default place for any.
fn letters() -> Vec<Row> {
    let mut rows = three();
    for row in &mut rows {
        row.default_target = None;
    }
    if let RowState::Mounted { at, .. } = &mut rows[0].state {
        *at = PathBuf::from("Z:\\");
    }
    rows[0].location = Some(PathBuf::from("Z:\\"));
    rows[1].location = Some(PathBuf::from("Y:\\"));
    rows
}

/// The drive letters named in `taken` as the bit set of letters in use.
fn letters_set(taken: &str) -> u32 {
    taken
        .bytes()
        .fold(0, |set, l| set | 1 << (l.to_ascii_uppercase() - b'A'))
}

fn twenty_five() -> Vec<Row> {
    let mut rows = vec![
        photos_in_window(),
        window_row(
            "Music",
            mounted_state("Music", Some((30_000_000_000, 29_900_000_000)), None),
            None,
            false,
        ),
        window_row(
            "Datasets",
            mounted_state("Datasets", Some((410_000_000_000, 52_000_000_000)), None),
            None,
            true,
        ),
    ];
    for n in 4..=25u64 {
        let last = (n % 3 != 0).then_some((n * 2_000_000_000, 1_000_000_000 + n * 50_000_000));
        rows.push(idle(&format!("Project {n:02}"), last, None, n % 4 == 0));
    }
    rows
}

fn long_paths() -> Vec<Row> {
    let deep = "/Users/me/Documents/Projects/Clients/2019/Scans/Family archive originals before the restoration work started/Mount here";
    let family = "Family archive \u{2013} scanned letters and photographs 1962\u{2013}1998";
    let backup = "Old laptop backup 2019-03-14 before the move to the new flat";
    vec![
        window_row(
            family,
            mounted_state(family, Some((12_400_000_000, 3_900_000_000)), None),
            Some(deep),
            false,
        ),
        window_row(
            backup,
            RowState::Failed {
                line: "mount point /Users/me/Documents/Mounts/Old laptop backup is not empty (3 items inside it)"
                    .to_owned(),
                at_start: false,
            },
            Some(deep),
            true,
        ),
        idle("Scans 2019", None, Some(deep), false),
    ]
}

fn states() -> Vec<Row> {
    let figures = Some((8_000_000_000, 2_000_000_000));
    let mut busy = mounted_state("Busy", figures, None);
    let mut stale = mounted_state("Stale", figures, None);
    let mut damage = mounted_state("Damage", figures, None);
    let mut eject_failed = mounted_state("Eject failed", figures, None);
    if let RowState::Mounted { eject, .. } = &mut busy {
        *eject = Some(EjectNote::Busy("the volume is in use".into()));
    }
    if let RowState::Mounted { stale, .. } = &mut stale {
        *stale = true;
    }
    if let RowState::Mounted { healed, .. } = &mut damage {
        *healed = 3;
    }
    if let RowState::Mounted { eject, .. } = &mut eject_failed {
        *eject = Some(EjectNote::Failed("volume is busy: 3 processes".into()));
    }
    let timed = |name, squeeze| {
        window_row(
            name,
            mounted_state(name, figures, Some(squeeze)),
            None,
            false,
        )
    };
    vec![
        window_row("Busy", busy, None, false),
        window_row("Stale", stale, None, false),
        window_row("Damage", damage, None, false),
        window_row("Eject failed", eject_failed, None, false),
        timed("Caught up", caught_up()),
        timed("Counting down", counting_down()),
        timed("Held back", held_back()),
        window_row("Waiting", RowState::Waiting, None, true),
        window_row("Mounting", RowState::Mounting, None, false),
        window_row("Ejecting", RowState::Ejecting, None, false),
        window_row(
            "Unconfirmed",
            RowState::Unconfirmed {
                line: "the volume didn't appear within 60 seconds".to_owned(),
                at_start: false,
            },
            None,
            false,
        ),
    ]
}

fn encrypted_rows() -> Vec<Row> {
    let long = "Family archive \u{2013} scanned letters and photographs 1962\u{2013}1998";
    let idle_state = RowState::NotMounted { last_figures: None };
    let mut rows = [
        window_row(
            "Work files",
            locked_state(Lock::NeedsKey, None, false, None),
            None,
            false,
        ),
        window_row(
            "Taxes",
            locked_state(Lock::KeyFile, None, true, None),
            None,
            true,
        ),
        window_row(
            "Photos 2024",
            mounted_state("Photos 2024", Some((12_400_000_000, 3_900_000_000)), None),
            None,
            false,
        ),
        window_row(long, idle_state.clone(), None, false),
        window_row(
            "Old laptop backup",
            locked_state(Lock::Downgraded, None, false, None),
            None,
            false,
        ),
        window_row(
            "Datasets",
            RowState::Converting(Converting {
                kind: ConvertKind::Encrypt,
                step: ConvertStep::Working {
                    done: 42,
                    total: 100,
                },
                cancelling: false,
            }),
            None,
            false,
        ),
    ];
    // The last is being encrypted: not encrypted yet.
    let converting = rows.len() - 1;
    for row in rows.iter_mut().take(converting) {
        row.encrypted = true;
    }
    rows.into()
}

// ---- the unlock and conversion sheets ------------------------------------------------------------

/// A made-up recovery code for pictures and tests: it has the shape of one and
/// is not one.
pub const MADE_UP_CODE: &str = "7K3M-9QXT-B2VD-HW5N-0RJ8-C4YE-P6GS-TZ1A";

/// `path`, absolute where the sheets' fields want it: the fixtures' paths are
/// written as the Mac has them, and Windows puts them on the current drive.
#[must_use]
pub fn on_this_os(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// Where the pictures' volume and its key file are.
const IMAGE: &str = "/Users/me/Photos 2024.chonk";
const KEY_FILE: &str = "/Users/me/Keys/Photos 2024.chonk-key";

/// A state of the unlock sheet or of the conversion sheet worth a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum SealFixture {
    UnlockSaved,
    UnlockKeyFile,
    UnlockCode,
    UnlockOneWay,
    UnlockCannotSave,
    UnlockWrongKey,
    UnlockWrongCode,
    UnlockKeyMissing,
    UnlockSavedFailed,
    UnlockCancelled,
    Unlocking,
    Downgraded,
    EncryptEmpty,
    EncryptFilled,
    EncryptBeside,
    EncryptNoCode,
    EncryptRefused,
    EncryptCannotSave,
    EncryptAgain,
    Code,
    CodeCopiedTicked,
    Starting,
    Copying,
    Checking,
    Stopping,
    Decrypting,
    Encrypted,
    EncryptedNoCode,
    EncryptedNotSaved,
    Decrypted,
    FailedWithCode,
    FailedEarly,
    Stopped,
    StoppedEarly,
    NotKnown,
    FoundEncrypted,
    Left,
    BothMoved,
    Already,
    DecryptThreeWays,
    DecryptWrongKey,
}

impl SealFixture {
    /// Every fixture, in order.
    pub const ALL: [SealFixture; 41] = [
        SealFixture::UnlockSaved,
        SealFixture::UnlockKeyFile,
        SealFixture::UnlockCode,
        SealFixture::UnlockOneWay,
        SealFixture::UnlockCannotSave,
        SealFixture::UnlockWrongKey,
        SealFixture::UnlockWrongCode,
        SealFixture::UnlockKeyMissing,
        SealFixture::UnlockSavedFailed,
        SealFixture::UnlockCancelled,
        SealFixture::Unlocking,
        SealFixture::Downgraded,
        SealFixture::EncryptEmpty,
        SealFixture::EncryptFilled,
        SealFixture::EncryptBeside,
        SealFixture::EncryptNoCode,
        SealFixture::EncryptRefused,
        SealFixture::EncryptCannotSave,
        SealFixture::EncryptAgain,
        SealFixture::Code,
        SealFixture::CodeCopiedTicked,
        SealFixture::Starting,
        SealFixture::Copying,
        SealFixture::Checking,
        SealFixture::Stopping,
        SealFixture::Decrypting,
        SealFixture::Encrypted,
        SealFixture::EncryptedNoCode,
        SealFixture::EncryptedNotSaved,
        SealFixture::Decrypted,
        SealFixture::FailedWithCode,
        SealFixture::FailedEarly,
        SealFixture::Stopped,
        SealFixture::StoppedEarly,
        SealFixture::NotKnown,
        SealFixture::FoundEncrypted,
        SealFixture::Left,
        SealFixture::BothMoved,
        SealFixture::Already,
        SealFixture::DecryptThreeWays,
        SealFixture::DecryptWrongKey,
    ];

    /// The unlock sheet's fixtures (the render's `unlock` set); the others
    /// are its `convert` set.
    #[must_use]
    pub fn is_unlock(self) -> bool {
        (self as usize) <= SealFixture::Downgraded as usize
    }

    /// A file-name-safe name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            SealFixture::UnlockSaved => "saved",
            SealFixture::UnlockKeyFile => "key-file",
            SealFixture::UnlockCode => "code",
            SealFixture::UnlockOneWay => "one-way",
            SealFixture::UnlockCannotSave => "cannot-save",
            SealFixture::UnlockWrongKey => "wrong-key",
            SealFixture::UnlockWrongCode => "wrong-code",
            SealFixture::UnlockKeyMissing => "key-missing",
            SealFixture::UnlockSavedFailed => "saved-failed",
            SealFixture::UnlockCancelled => "cancelled",
            SealFixture::Unlocking => "unlocking",
            SealFixture::Downgraded => "not-encrypted",
            SealFixture::EncryptEmpty => "e1-empty",
            SealFixture::EncryptFilled => "e1-filled",
            SealFixture::EncryptBeside => "e1-beside-volume",
            SealFixture::EncryptNoCode => "e1-no-code",
            SealFixture::EncryptRefused => "e1-refused",
            SealFixture::EncryptCannotSave => "e1-cannot-save",
            SealFixture::EncryptAgain => "e1-again",
            SealFixture::Code => "e2-code",
            SealFixture::CodeCopiedTicked => "e2-code-copied-ticked",
            SealFixture::Starting => "e3-starting",
            SealFixture::Copying => "e3-copying",
            SealFixture::Checking => "e3-checking",
            SealFixture::Stopping => "e3-stopping",
            SealFixture::Decrypting => "e3-decrypting",
            SealFixture::Encrypted => "e4-encrypted",
            SealFixture::EncryptedNoCode => "e4-encrypted-no-code",
            SealFixture::EncryptedNotSaved => "e4-encrypted-not-saved",
            SealFixture::Decrypted => "e4-decrypted",
            SealFixture::FailedWithCode => "e5-failed-with-code",
            SealFixture::FailedEarly => "e5-failed-early-reason",
            SealFixture::Stopped => "e5-stopped",
            SealFixture::StoppedEarly => "e5-stopped-early",
            SealFixture::NotKnown => "e5-not-known",
            SealFixture::FoundEncrypted => "e5-found-encrypted",
            SealFixture::Left => "e5-something-left",
            SealFixture::BothMoved => "e5-both-moved",
            SealFixture::Already => "e5-already-encrypted",
            SealFixture::DecryptThreeWays => "d1-three-ways",
            SealFixture::DecryptWrongKey => "d1-wrong-key",
        }
    }

    /// The window and what is open over it, as `profile` has them.
    #[must_use]
    pub fn scene(self, profile: &'static OsProfile) -> (window::View, window::State) {
        let (row, modal) = if self.is_unlock() {
            self.unlock_scene(profile)
        } else {
            self.convert_scene(profile)
        };
        let mut rows = vec![row];
        rows.extend(three().into_iter().skip(1));
        let snapshot = snapshot(rows, Vec::new());
        let view = window::view(&snapshot, &on_this_os(HOME), profile);
        let mut state = window::State::default();
        state.modal = Some(modal);
        (view, state)
    }

    fn row(encrypted: bool, saved_key: bool, state: RowState) -> Row {
        let mut row = window_row("Photos 2024", state, None, false);
        row.image = on_this_os(IMAGE);
        row.encrypted = encrypted;
        row.key_file = encrypted.then(|| on_this_os(KEY_FILE));
        row.saved_key = saved_key;
        row
    }

    fn item(row: &Row, profile: &'static OsProfile) -> images::Item {
        let snapshot = snapshot(vec![row.clone()], Vec::new());
        images::view(&snapshot, &on_this_os(HOME), profile)
            .items
            .remove(0)
    }

    fn unlock_scene(self, profile: &'static OsProfile) -> (Row, window::Modal) {
        let both = vec![WayKind::KeyFile, WayKind::RecoveryCode];
        let mut info = UnlockInfo {
            encrypted: true,
            ways: both,
            saved_key: false,
            cannot_save: None,
        };
        let (mut why, mut tried) = (Lock::NeedsKey, None);
        let mut saved = false;
        match self {
            SealFixture::UnlockSaved | SealFixture::UnlockCancelled => saved = true,
            SealFixture::UnlockOneWay => info.ways = vec![WayKind::KeyFile],
            SealFixture::UnlockCannotSave => {
                info.cannot_save = Some("this computer can't".to_owned());
            }
            SealFixture::UnlockWrongKey => {
                (why, tried) = (Lock::WrongKey, Some(WayKind::KeyFile));
            }
            SealFixture::UnlockWrongCode => {
                (why, tried) = (Lock::WrongKey, Some(WayKind::RecoveryCode));
            }
            SealFixture::UnlockKeyMissing => why = Lock::KeyFile,
            SealFixture::UnlockSavedFailed => {
                why = Lock::SavedKey;
                saved = true;
            }
            SealFixture::Downgraded => why = Lock::Downgraded,
            _ => {}
        }
        if self == SealFixture::UnlockCancelled {
            why = Lock::Cancelled;
        }
        info.saved_key = saved;
        let state = locked_state(why, Some(info.clone()), false, tried);
        let row = Self::row(true, saved, state);
        let item = Self::item(&row, profile);
        let RowState::Locked(locked) = &item.row else {
            unreachable!("the row was built locked");
        };
        let mut sheet = unlock::Sheet::new(&item, locked, &on_this_os(HOME), None, false);
        match self {
            SealFixture::UnlockCode | SealFixture::UnlockWrongCode => {
                sheet.picker.choose(Choice::Code);
                sheet.picker.code = MADE_UP_CODE.to_owned();
                if self == SealFixture::UnlockWrongCode {
                    sheet
                        .picker
                        .refused(Lock::WrongKey, Some(WayKind::RecoveryCode));
                }
            }
            SealFixture::Unlocking => {
                let _ = sheet.confirm(Duration::ZERO);
            }
            _ => {}
        }
        (row, window::Modal::Unlock(sheet))
    }

    fn convert_scene(self, profile: &'static OsProfile) -> (Row, window::Modal) {
        let decrypt = matches!(
            self,
            SealFixture::Decrypting
                | SealFixture::Decrypted
                | SealFixture::DecryptThreeWays
                | SealFixture::DecryptWrongKey
        );
        let kind = if decrypt {
            ConvertKind::Decrypt
        } else {
            ConvertKind::Encrypt
        };
        let saved = self == SealFixture::DecryptThreeWays;
        let idle = Self::row(decrypt, saved, RowState::NotMounted { last_figures: None });
        let item = Self::item(&idle, profile);
        let mut sheet = convert::Sheet::new(&item, kind, &on_this_os(HOME));
        match self {
            SealFixture::EncryptEmpty | SealFixture::DecryptThreeWays => {}
            SealFixture::EncryptBeside => sheet.key_path = "~/Photos 2024.chonk-key".to_owned(),
            _ => sheet.key_path = "~/Keys/Photos 2024.chonk-key".to_owned(),
        }
        if self == SealFixture::EncryptNoCode || self == SealFixture::EncryptedNoCode {
            sheet.recovery_code = false;
        }
        if self == SealFixture::EncryptCannotSave || self == SealFixture::EncryptedNotSaved {
            sheet.save_key = true;
        }
        let converting = |step, cancelling| {
            RowState::Converting(Converting {
                kind,
                step,
                cancelling,
            })
        };
        let working = |done| converting(ConvertStep::Working { done, total: 100 }, false);
        let code = converting(ConvertStep::SaveCode(Secret::new(MADE_UP_CODE)), false);
        // The CLI says that on standard output; the fixtures' lines agree.
        let failed = |line: String, why, after| RowState::ConvertFailed {
            kind,
            why,
            after,
            made_key: line
                .contains("was made and is kept")
                .then(|| on_this_os(KEY_FILE)),
            line,
        };
        let unchanged = format!("{IMAGE} is unchanged");
        let kept = format!(
            "; the key file {KEY_FILE} was made and is kept (--use-key-file takes it next time)"
        );
        let void = "; the recovery code just shown opens nothing";
        let full = "No space left on device (os error 28)";

        // What the sheet has been through, then what the row says now.
        let mut seen: Vec<RowState> = Vec::new();
        let now = match self {
            SealFixture::EncryptEmpty
            | SealFixture::EncryptFilled
            | SealFixture::EncryptBeside
            | SealFixture::EncryptNoCode
            | SealFixture::DecryptThreeWays => None,
            SealFixture::EncryptRefused => Some(failed(
                format!(
                    "{unchanged}: can't create the key file {KEY_FILE}: File exists (os error 17)"
                ),
                None,
                After::AsItWas,
            )),
            SealFixture::EncryptCannotSave => {
                // The CLI's own lines where its key store can't ask.
                let why = if *profile == crate::platform::profile::MACOS {
                    "this Mac can't ask you (Touch ID or login password; LocalAuthentication \
                     error -1004)"
                } else {
                    "Windows Hello is not set up for this account (Settings > Accounts > \
                     Sign-in options)"
                };
                Some(failed(
                    format!("can't save a key on this computer: {why}"),
                    None,
                    After::NotBegun,
                ))
            }
            SealFixture::EncryptAgain => {
                seen.push(working(10));
                Some(failed(
                    format!("{unchanged}{kept}: {full}"),
                    None,
                    After::AsItWas,
                ))
            }
            SealFixture::Code | SealFixture::CodeCopiedTicked => Some(code),
            SealFixture::Starting => Some(converting(
                ConvertStep::Working { done: 0, total: 0 },
                false,
            )),
            SealFixture::Copying | SealFixture::Decrypting => Some(working(42)),
            SealFixture::Checking => Some(working(71)),
            SealFixture::Stopping => Some(converting(
                ConvertStep::Working {
                    done: 42,
                    total: 100,
                },
                true,
            )),
            SealFixture::Encrypted
            | SealFixture::EncryptedNoCode
            | SealFixture::EncryptedNotSaved
            | SealFixture::Decrypted => {
                if matches!(
                    self,
                    SealFixture::Encrypted | SealFixture::EncryptedNotSaved
                ) {
                    seen.push(code);
                }
                seen.push(working(99));
                Some(RowState::Converted {
                    kind,
                    save_failed: self == SealFixture::EncryptedNotSaved,
                })
            }
            SealFixture::FailedWithCode => {
                seen.push(code);
                seen.push(working(42));
                Some(failed(
                    format!("{unchanged}{kept}{void}: {full}"),
                    None,
                    After::AsItWas,
                ))
            }
            SealFixture::FailedEarly => {
                seen.push(working(3));
                Some(failed(
                    format!("{unchanged}{kept}: can't read the volume: Input/output error"),
                    None,
                    After::AsItWas,
                ))
            }
            SealFixture::Stopped => {
                seen.push(working(42));
                Some(RowState::ConvertStopped {
                    kind,
                    made_key: None,
                    last_figures: None,
                })
            }
            SealFixture::StoppedEarly => Some(RowState::ConvertStopped {
                kind,
                made_key: Some(on_this_os(KEY_FILE)),
                last_figures: None,
            }),
            SealFixture::NotKnown | SealFixture::FoundEncrypted | SealFixture::Already => {
                seen.push(code);
                seen.push(working(99));
                Some(failed(
                    NO_WORD.to_owned(),
                    None,
                    if self == SealFixture::FoundEncrypted {
                        After::Found { encrypted: true }
                    } else {
                        After::NotKnown
                    },
                ))
            }
            SealFixture::BothMoved => {
                seen.push(code);
                seen.push(working(42));
                Some(failed(
                    format!(
                        "{IMAGE}{UNCLEAR}: the volume as it was is called {IMAGE}.converting \
                         now; {NEW_ELSEWHERE}{kept}; {CODE_LEFT}"
                    ),
                    None,
                    After::NotKnown,
                ))
            }
            SealFixture::Left => {
                seen.push(code);
                seen.push(working(42));
                Some(failed(
                    format!(
                        "{unchanged}; {NEW_STAYS}Photos 2024.chonk.converting{kept}; {CODE_LEFT}"
                    ),
                    None,
                    After::Found { encrypted: false },
                ))
            }
            SealFixture::DecryptWrongKey => Some(failed(
                format!("{unchanged}: the key doesn't open it"),
                Some(Lock::WrongKey),
                After::NotBegun,
            )),
            _ => None,
        };
        let Some(now) = now else {
            return (idle, window::Modal::Convert(sheet));
        };
        let _ = sheet.confirm(Duration::ZERO, &idle.state);
        for state in &seen {
            sheet.observe(Duration::ZERO, state);
        }
        match self {
            SealFixture::Stopped | SealFixture::StoppedEarly => {
                let _ = sheet.stop();
            }
            SealFixture::Already => {
                sheet.observe(Duration::ZERO, &now);
                sheet.try_again();
                let _ = sheet.confirm(Duration::ZERO, &now);
                let line = format!("{IMAGE} is already encrypted");
                let refused = failed(line, None, After::AlreadyEncrypted);
                return (
                    Self::row(true, saved, refused),
                    window::Modal::Convert(sheet),
                );
            }
            SealFixture::EncryptAgain => {
                sheet.observe(Duration::ZERO, &now);
                sheet.try_again();
                return (idle, window::Modal::Convert(sheet));
            }
            _ => {}
        }
        (
            Self::row(decrypt, saved, now),
            window::Modal::Convert(sheet),
        )
    }
}

// ---- the mount sheet and Settings -----------------------------------------------------------------

/// The home folder the fixtures' paths are under.
const HOME: &str = "/Users/me";

/// A state of the mount sheet worth a picture; the Images section of W3 is behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetFixture {
    /// S1: a new image, the field empty, a default folder set.
    New,
    /// S2: S1 with a location that isn't accepted.
    InputError,
    /// S3: the CLI refused the mount the sheet started.
    Refused,
    /// S4: Change location of a known image.
    Change,
    /// S5: the mount the sheet started is running.
    Mounting,
    /// S6: no default folder, a long image path.
    NoDefault,
    /// S7: S3 at the least window size.
    Narrow,
    /// S8: a new image on drive letters, `Z:` chosen, the list closed.
    LettersNew,
    /// S9: S8 with the list open: seven free letters, so no scrolling.
    LettersOpen,
    /// S10: a known image whose saved letter `Y:` is taken: the note, `Z:`
    /// picked for it.
    LettersTaken,
    /// S11: S8 after something else took `Z:`: the error, Mount disabled.
    LettersBecameTaken,
    /// S12: every letter taken: the control is disabled.
    LettersNone,
    /// S13: S8 with the list open and 22 free letters, so it scrolls.
    LettersScroll,
}

impl SheetFixture {
    /// Every fixture, in order.
    pub const ALL: [SheetFixture; 7] = [
        SheetFixture::New,
        SheetFixture::InputError,
        SheetFixture::Refused,
        SheetFixture::Change,
        SheetFixture::Mounting,
        SheetFixture::NoDefault,
        SheetFixture::Narrow,
    ];

    /// The fixtures drawn where mount points are `target`: [`Self::ALL`], and on
    /// drive letters the ones that only exist there.
    #[must_use]
    pub fn for_target(target: TargetKind) -> Vec<SheetFixture> {
        let mut all = Self::ALL.to_vec();
        if target == TargetKind::DriveLetters {
            all.extend([
                SheetFixture::LettersNew,
                SheetFixture::LettersOpen,
                SheetFixture::LettersTaken,
                SheetFixture::LettersBecameTaken,
                SheetFixture::LettersNone,
                SheetFixture::LettersScroll,
            ]);
        }
        all
    }

    /// The drive letters in use behind a letter fixture (a string of letters);
    /// `None` for a folder fixture.
    fn taken_letters(self) -> Option<&'static str> {
        Some(match self {
            SheetFixture::LettersNew | SheetFixture::LettersScroll => "CW",
            SheetFixture::LettersOpen => "CDEFGHIJKLMNOPQRSTW",
            SheetFixture::LettersTaken => "CWY",
            SheetFixture::LettersBecameTaken => "CWZ",
            SheetFixture::LettersNone => "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            _ => return None,
        })
    }

    /// A file-name-safe name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            SheetFixture::LettersNew => "letters-new",
            SheetFixture::LettersOpen => "letters-open",
            SheetFixture::LettersTaken => "letters-taken",
            SheetFixture::LettersBecameTaken => "letters-became-taken",
            SheetFixture::LettersNone => "letters-none",
            SheetFixture::LettersScroll => "letters-scroll",
            SheetFixture::New => "new",
            SheetFixture::InputError => "input-error",
            SheetFixture::Refused => "refused",
            SheetFixture::Change => "change",
            SheetFixture::Mounting => "mounting",
            SheetFixture::NoDefault => "no-default",
            SheetFixture::Narrow => "narrow",
        }
    }

    /// The window's size for the picture, in logical pixels.
    #[must_use]
    pub fn size(self) -> (f32, f32) {
        match self {
            SheetFixture::Narrow => (760.0, 460.0),
            _ => (900.0, 580.0),
        }
    }

    /// The snapshot behind the sheet: W3's, plus the row the sheet's own
    /// mount gave its image when it has started one.
    #[must_use]
    pub fn snapshot(self) -> Snapshot {
        if let Some(taken) = self.taken_letters() {
            return self.letter_snapshot(taken);
        }
        let mut rows = three();
        match self {
            SheetFixture::Refused | SheetFixture::Narrow => rows.push(sheet_row(
                "/Users/me/Music.chonk",
                "Music",
                RowState::Failed {
                    line: "mount point /Users/me/chonk/Music is not empty".to_owned(),
                    at_start: false,
                },
            )),
            SheetFixture::Mounting => rows.push(sheet_row(
                "/Users/me/Downloads/Photos 2024.chonk",
                "Photos 2024",
                RowState::Mounting,
            )),
            _ => {}
        }
        let mut s = snapshot(rows, Vec::new());
        if self != SheetFixture::NoDefault {
            s.default_folder = Some(PathBuf::from("/Users/me/chonk"));
        }
        s
    }

    /// The snapshot behind a drive-letter sheet: W12's rows with the mounted
    /// image on `W:`, no default folder, and `taken` as the letters in use.
    /// (`Z:` and `Y:` stay free unless the state says otherwise.)
    fn letter_snapshot(self, taken: &str) -> Snapshot {
        let mut rows = letters();
        if let RowState::Mounted { at, .. } = &mut rows[0].state {
            *at = PathBuf::from("W:\\");
        }
        rows[0].location = Some(PathBuf::from("W:\\"));
        let mut s = snapshot(rows, Vec::new());
        s.letters_in_use = letters_set(taken);
        s
    }

    /// The sheet of a drive-letter fixture; `None` for the others.
    fn letter_sheet(self) -> Option<Sheet> {
        let taken = self.taken_letters()?;
        // The sheet starts from what was in use when it opened; "became
        // taken" is the snapshot's set, which already holds `Z:`.
        let opened_with = match self {
            SheetFixture::LettersBecameTaken => "CW",
            _ => taken,
        };
        let ctx = Context {
            home: Path::new(HOME),
            default_folder: None,
            target: TargetKind::DriveLetters,
            letters_in_use: letters_set(opened_with),
        };
        let mut sheet = match self {
            SheetFixture::LettersTaken => Sheet::letter_taken(
                PathBuf::from("/Users/me/images/Old laptop backup.chonk"),
                'Y',
                false,
                false,
                &ctx,
            ),
            _ => Sheet::mount(PathBuf::from("/Users/me/Downloads/Photos 2024.chonk"), &ctx),
        };
        sheet.letter_open = matches!(
            self,
            SheetFixture::LettersOpen | SheetFixture::LettersScroll
        );
        Some(sheet)
    }

    /// The open sheet.
    #[must_use]
    pub fn sheet(self) -> Sheet {
        if let Some(sheet) = self.letter_sheet() {
            return sheet;
        }
        let snapshot = self.snapshot();
        let ctx = Context {
            home: Path::new(HOME),
            default_folder: snapshot.default_folder.as_deref(),
            target: TargetKind::Folders,
            letters_in_use: 0,
        };
        let downloads = || PathBuf::from("/Users/me/Downloads/Photos 2024.chonk");
        let mut sheet = match self {
            SheetFixture::New | SheetFixture::InputError | SheetFixture::Mounting => {
                Sheet::mount(downloads(), &ctx)
            }
            SheetFixture::Refused | SheetFixture::Narrow => {
                Sheet::mount(PathBuf::from("/Users/me/Music.chonk"), &ctx)
            }
            SheetFixture::Change => Sheet::change(
                PathBuf::from("/Users/me/images/Old laptop backup.chonk"),
                Some(Path::new("/Users/me/Mounts/backup")),
                true,
                false,
                &ctx,
            ),
            SheetFixture::LettersNew
            | SheetFixture::LettersOpen
            | SheetFixture::LettersTaken
            | SheetFixture::LettersBecameTaken
            | SheetFixture::LettersNone
            | SheetFixture::LettersScroll => unreachable!("answered by letter_sheet"),
            SheetFixture::NoDefault => Sheet::mount(
                PathBuf::from(
                    "/Users/me/Documents/Projects/Clients/2019/Archive/Scans/Family archive \u{2013} scanned letters and photographs 1962\u{2013}1998.chonk",
                ),
                &ctx,
            ),
        };
        match self {
            SheetFixture::InputError => "Mounts/photos".clone_into(&mut sheet.location),
            SheetFixture::Refused | SheetFixture::Narrow => {
                "~/chonk/Music".clone_into(&mut sheet.location);
                sheet.mount_at_start = true;
                sheet.confirm(Duration::ZERO, &Progress::Idle);
            }
            SheetFixture::Mounting => {
                "~/Mounts/photos".clone_into(&mut sheet.location);
                sheet.confirm(Duration::ZERO, &Progress::Idle);
            }
            _ => {}
        }
        sheet
    }
}

/// A row of an image outside `/Users/me/images/`.
fn sheet_row(image: &str, name: &str, state: RowState) -> Row {
    Row {
        image: PathBuf::from(image),
        ..window_row(name, state, None, false)
    }
}

/// A state of the Settings section worth a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsFixture {
    /// P1: login off, a default folder, setup Ready.
    Ready,
    /// P2: login on, no default folder, setup not checked.
    NotChecked,
    /// P3: login unavailable, setup checking.
    Unavailable,
    /// P4: login off, the mount tool doesn't start.
    CantStart,
    /// P5: login on, the trial mount failed.
    TrialFailed,
    /// P6: a failed Start at login change, setup without an answer.
    LoginError,
    /// P7: the CLI is missing.
    CliMissing,
    /// P8: P4 at the least window size.
    Narrow,
}

impl SettingsFixture {
    /// Every fixture, in order.
    pub const ALL: [SettingsFixture; 8] = [
        SettingsFixture::Ready,
        SettingsFixture::NotChecked,
        SettingsFixture::Unavailable,
        SettingsFixture::CantStart,
        SettingsFixture::TrialFailed,
        SettingsFixture::LoginError,
        SettingsFixture::CliMissing,
        SettingsFixture::Narrow,
    ];

    /// A file-name-safe name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            SettingsFixture::Ready => "ready",
            SettingsFixture::NotChecked => "not-checked",
            SettingsFixture::Unavailable => "unavailable",
            SettingsFixture::CantStart => "cant-start",
            SettingsFixture::TrialFailed => "trial-failed",
            SettingsFixture::LoginError => "login-error",
            SettingsFixture::CliMissing => "cli-missing",
            SettingsFixture::Narrow => "narrow",
        }
    }

    /// The window's size for the picture, in logical pixels.
    #[must_use]
    pub fn size(self) -> (f32, f32) {
        match self {
            SettingsFixture::Narrow => (760.0, 460.0),
            _ => (900.0, 580.0),
        }
    }

    /// The snapshot of the state.
    #[must_use]
    pub fn snapshot(self) -> Snapshot {
        let mut s = snapshot(Vec::new(), Vec::new());
        s.default_folder = Some(PathBuf::from("/Users/me/chonk"));
        let cant_start = || {
            Setup::CantStart(
                "dyld[812]: Library not loaded: /usr/local/lib/libfuse3.4.dylib".to_owned(),
            )
        };
        match self {
            SettingsFixture::Ready => {}
            SettingsFixture::NotChecked => {
                s.login = login::State::On;
                s.default_folder = None;
                s.setup = Setup::NotChecked;
            }
            SettingsFixture::Unavailable => {
                s.login = login::State::Unavailable(
                    login::Refusal::NotInstalled(PathBuf::from(
                        "/Users/me/Projects/chonkfs/target/release/chonkfs.app",
                    ))
                    .to_string(),
                );
                s.setup = Setup::Checking;
            }
            SettingsFixture::CantStart | SettingsFixture::Narrow => s.setup = cant_start(),
            SettingsFixture::TrialFailed => {
                s.login = login::State::On;
                s.setup = Setup::TrialFailed(
                    "mount_macfuse: the file system extension is not enabled in System Settings"
                        .to_owned(),
                );
            }
            SettingsFixture::LoginError => {
                s.login_error = Some(
                    "can't write /Users/me/Library/LaunchAgents/dev.izzat.chonkfs.login.plist: Permission denied (os error 13)"
                        .to_owned(),
                );
                s.setup = Setup::NoAnswer;
            }
            SettingsFixture::CliMissing => s.setup = Setup::CliMissing,
        }
        s
    }
}
