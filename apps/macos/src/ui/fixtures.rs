//! Snapshots for the surfaces' renders and tests: fixed states built directly
//! (no clock, no files), so every picture of a state is the same one. [`Fixture`]
//! is for the menu bar surface, [`WindowFixture`] for the main window.

use std::path::PathBuf;

use chonkfs_registry::status::Squeeze;

use crate::login;
use crate::model::{Attention, EjectNote, Row, RowState, Setup, Snapshot, SqueezeView, menu_of};
use crate::state::images::Totals;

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
}

impl Fixture {
    /// Every fixture, in order.
    pub const ALL: [Fixture; 8] = [
        Fixture::Nothing,
        Fixture::One,
        Fixture::FiveLongNames,
        Fixture::Attention,
        Fixture::Squeezing,
        Fixture::Stale,
        Fixture::Eight,
        Fixture::EjectBusy,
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
        }
    }
}

fn snapshot(rows: Vec<Row>, attention: Vec<Attention>) -> Snapshot {
    Snapshot {
        menu: menu_of(&rows),
        rows,
        setup: Setup::Ready,
        login: login::State::Off,
        attention,
        default_folder: None,
    }
}

fn squeeze(state: Squeeze, progress: Option<(u64, u64)>) -> SqueezeView {
    SqueezeView {
        state,
        phase: progress.map(|_| "pack".to_owned()),
        done: progress.map(|p| p.0),
        total: progress.map(|p| p.1),
        detail: None,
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
            Some(squeeze(Squeeze::Waiting, None)),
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
            squeeze,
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
}

impl WindowFixture {
    /// Every fixture, in order.
    pub const ALL: [WindowFixture; 11] = [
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
    ];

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
        }
    }

    /// The window's size for the picture, in logical pixels.
    #[must_use]
    pub fn size(self) -> (f32, f32) {
        match self {
            WindowFixture::Narrow => (760.0, 460.0),
            // Eight rows, one of each state: tall enough that none is scrolled out.
            WindowFixture::States => (900.0, 900.0),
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
            WindowFixture::Narrow => {
                let mut rows = vec![photos_in_window(), music_failed()];
                rows.extend(three().into_iter().skip(1));
                snapshot(rows, vec![Attention::StartFailures { count: 1 }])
            }
        };
        s.default_folder = Some(PathBuf::from("/Users/me/chonk"));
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
        squeeze,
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
    vec![
        window_row("Busy", busy, None, false),
        window_row("Stale", stale, None, false),
        window_row("Damage", damage, None, false),
        window_row("Eject failed", eject_failed, None, false),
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
