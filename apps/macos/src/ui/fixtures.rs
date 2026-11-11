//! Snapshots for the surfaces' renders and tests: fixed states built directly
//! (no clock, no files), so every picture of a state is the same one.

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
