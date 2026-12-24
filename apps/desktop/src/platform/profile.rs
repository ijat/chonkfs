//! What differs between the operating systems in the App, as data (plan M3
//! D9): the words, the tray rules, the shortcut key, the kind of mount target
//! and the pages the App opens.
//!
//! Both tables, [`MACOS`] and [`WINDOWS`], compile on every OS with a GUI, so
//! the Mac can render the Windows screens offscreen and tests check both for
//! consistency. Each OS arm exports the one that applies as `PROFILE`; only
//! `ui/host.rs` reads it, and hands it to the views. No `cfg` and no runtime OS
//! test belongs here or in the views.

use lune_ui::tray::TrayPlatform;

use crate::controller::Urls;
use crate::login::Rule;
use crate::mountpoint::TargetKind;

/// The Dokany releases page, where Dokany 2 comes from.
pub const DOKANY_URL: &str = "https://github.com/dokan-dev/dokany/releases";
/// The Startup apps page of Windows Settings.
pub const STARTUP_APPS_URL: &str = "ms-settings:startupapps";

/// The modifier the window's own keys (close, quit) are chorded with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutModifier {
    /// Cmd (macOS).
    Super,
    /// Ctrl (Windows).
    Control,
}

/// The tray icon's side in pixels: `small` below the scale
/// `large_from_percent` / 100, `large` from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IconPx {
    /// The side on a display below the large scale.
    pub small: u32,
    /// The side from it.
    pub large: u32,
    /// The display scale, in percent, from which the large icon is used.
    pub large_from_percent: u32,
}

impl IconPx {
    /// The side for a display at `scale`.
    #[must_use]
    pub fn at(self, scale: f64) -> u32 {
        if scale * 100.0 >= f64::from(self.large_from_percent) {
            self.large
        } else {
            self.small
        }
    }
}

/// The OS nouns and sentences the views use. A sentence is kept whole in one
/// place; where it only names a thing, the thing is a field and the sentence is
/// built around it, so the Mac wording survives with only the nouns swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Words {
    /// This machine, as a sentence names it: "this Mac", "this PC".
    pub computer: &'static str,
    /// What the check before a saved key is used asks for: "Touch ID or your
    /// login password", "Windows Hello".
    pub asks_with: &'static str,
    /// Why no key can be saved here, in the App's words; `None` where the
    /// CLI's own reason says what to do.
    pub cannot_save: Option<&'static str>,
    /// What opens a folder or a drive: "Finder", "File Explorer".
    pub file_manager: &'static str,
    /// Where the status item sits: "the menu bar", "the notification area".
    pub item_place: &'static str,
    /// The verb for starting a session: "log in", "sign in".
    pub sign_in: &'static str,
    /// The mount tool the App needs: "macFUSE", "Dokany 2".
    pub driver: &'static str,
    /// The button that takes you to where the driver comes from.
    pub get_driver: &'static str,
    /// The paragraph under every setup state but Ready.
    pub instructions: &'static str,
    /// Where an image without a location mounts, after "Mounts": "under
    /// /Volumes", "at a free drive letter, nearest Z:".
    pub default_place: &'static str,
    /// The title of the row that says where the OS can switch Start at login
    /// off.
    pub login_settings_title: &'static str,
    /// What that row says.
    pub login_settings_note: &'static str,
    /// The button of that row (and of the setup, where there is one).
    pub open_settings: &'static str,
    /// Why Start at login is unavailable when the App has no installed home,
    /// in place of the reason the login check gives; `None` keeps the
    /// check's own words.
    pub login_unavailable: Option<&'static str>,
}

/// Everything the views and the host take from the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OsProfile {
    /// Whose tray rules apply.
    pub tray: TrayPlatform,
    /// The tray icon's side.
    pub tray_icon: IconPx,
    /// The bar's look is read only once the item's rect has held still (macOS
    /// can report a rect that lies off every screen right after the item is
    /// made); false where the look doesn't need the rect.
    pub tone_waits_for_rect: bool,
    /// The bar's look is read again at every wake of the event loop, so a live
    /// light/dark switch reaches the glyph (M4 F5). Windows broadcasts that
    /// switch to every top-level window, which wakes the loop, and the read is
    /// one registry value. False where the look is read until known, then kept.
    pub tone_follows_switch: bool,
    /// The modifier of the window's own keys.
    pub shortcut: ShortcutModifier,
    /// What a mount point is.
    pub target: TargetKind,
    /// Which program may own the Start at login item (M4 D3).
    pub login_rule: Rule,
    /// A prompt for a saved key shows only over a window of the App that is in
    /// front: Windows Hello opens a prompt of a background or hidden parent
    /// behind everything, with no sign of it. Where false the prompt is the
    /// system's own and also comes at start.
    pub prompt_needs_window: bool,
    /// The words.
    pub words: Words,
    /// The pages the App opens.
    pub urls: Urls,
}

/// macOS: Finder, the menu bar, macFUSE, folders, Cmd.
pub const MACOS: OsProfile = OsProfile {
    tray: TrayPlatform::MacOs,
    tray_icon: IconPx {
        small: 18,
        large: 36,
        large_from_percent: 150,
    },
    tone_waits_for_rect: true,
    tone_follows_switch: false,
    shortcut: ShortcutModifier::Super,
    target: TargetKind::Folders,
    login_rule: Rule::MacBundle,
    prompt_needs_window: false,
    words: Words {
        computer: "this Mac",
        asks_with: "Touch ID or your login password",
        cannot_save: Some("This Mac can't ask for Touch ID or your login password now."),
        file_manager: "Finder",
        item_place: "the menu bar",
        sign_in: "log in",
        driver: "macFUSE",
        get_driver: "Get macFUSE",
        instructions: "chonkfs mounts images through macFUSE. If it isn't installed, get it from its site. Then open System Settings \u{2192} General \u{2192} Login Items & Extensions \u{2192} By Category \u{2192} File System Extensions and turn macFUSE on.",
        default_place: "under /Volumes",
        login_settings_title: "Login Items & Extensions",
        login_settings_note: "macOS may switch Start at login off under System Settings \u{2192} General \u{2192} Login Items & Extensions; turn it back on there.",
        open_settings: "Open System Settings",
        login_unavailable: None,
    },
    urls: Urls {
        driver_settings: Some("x-apple.systempreferences:com.apple.LoginItems-Settings.extension"),
        login_settings: "x-apple.systempreferences:com.apple.LoginItems-Settings.extension",
        driver_site: "https://macfuse.github.io/",
    },
};

/// Windows: File Explorer, the notification area, Dokany 2, drive letters, Ctrl.
pub const WINDOWS: OsProfile = OsProfile {
    tray: TrayPlatform::Windows,
    tray_icon: IconPx {
        small: 16,
        large: 32,
        large_from_percent: 150,
    },
    tone_waits_for_rect: false,
    tone_follows_switch: true,
    shortcut: ShortcutModifier::Control,
    target: TargetKind::DriveLetters,
    login_rule: Rule::WindowsProgram,
    prompt_needs_window: true,
    words: Words {
        computer: "this PC",
        asks_with: "Windows Hello",
        cannot_save: None,
        file_manager: "File Explorer",
        item_place: "the notification area",
        sign_in: "sign in",
        driver: "Dokany 2",
        get_driver: "Get Dokany",
        instructions: "chonkfs mounts images through Dokany 2. If it isn't installed, get it from its site (an administrator must install it). Then choose Check again.",
        default_place: "at a free drive letter, nearest Z:",
        login_settings_title: "Startup apps",
        login_settings_note: "Windows may switch Start at login off under Settings \u{2192} Apps \u{2192} Startup.",
        open_settings: "Open Settings",
        login_unavailable: Some("start at login needs chonkfs installed with its installer"),
    },
    urls: Urls {
        driver_settings: None,
        login_settings: STARTUP_APPS_URL,
        driver_site: DOKANY_URL,
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &Words) -> Vec<&'static str> {
        let mut all = vec![
            w.computer,
            w.asks_with,
            w.file_manager,
            w.item_place,
            w.sign_in,
            w.driver,
            w.get_driver,
            w.instructions,
            w.default_place,
            w.login_settings_title,
            w.login_settings_note,
            w.open_settings,
        ];
        all.extend(w.login_unavailable);
        all.extend(w.cannot_save);
        all
    }

    #[test]
    fn no_windows_string_names_the_mac() {
        let urls = [WINDOWS.urls.login_settings, WINDOWS.urls.driver_site];
        for text in words(&WINDOWS.words).into_iter().chain(urls) {
            for mac in [
                "Finder",
                "macFUSE",
                "/Volumes",
                "System Settings",
                "Cmd",
                "menu bar",
                "macOS",
                "apple",
            ] {
                assert!(!text.contains(mac), "{text:?} names {mac}");
            }
        }
    }

    #[test]
    fn the_macos_words_are_the_ones_the_app_always_had() {
        let w = MACOS.words;
        assert_eq!(w.file_manager, "Finder");
        assert_eq!(w.get_driver, "Get macFUSE");
        assert_eq!(w.open_settings, "Open System Settings");
        assert_eq!(w.login_settings_title, "Login Items & Extensions");
        assert_eq!(w.default_place, "under /Volumes");
        assert!(
            w.instructions
                .starts_with("chonkfs mounts images through macFUSE.")
        );
        assert_eq!(w.login_unavailable, None);
        assert_eq!(
            MACOS.urls.login_settings,
            "x-apple.systempreferences:com.apple.LoginItems-Settings.extension"
        );
        assert_eq!(MACOS.urls.driver_settings, Some(MACOS.urls.login_settings));
        assert_eq!(MACOS.urls.driver_site, "https://macfuse.github.io/");
        assert_eq!(MACOS.tray, TrayPlatform::MacOs);
        assert_eq!(MACOS.target, TargetKind::Folders);
        assert_eq!(MACOS.login_rule, Rule::MacBundle);
        const { assert!(MACOS.tone_waits_for_rect) };
        const { assert!(!MACOS.tone_follows_switch) };
        assert_eq!(MACOS.shortcut, ShortcutModifier::Super);
    }

    #[test]
    fn the_windows_pages_are_the_two_the_opener_allows() {
        assert_eq!(
            WINDOWS.urls.driver_site,
            "https://github.com/dokan-dev/dokany/releases"
        );
        assert_eq!(WINDOWS.urls.login_settings, "ms-settings:startupapps");
        assert_eq!(WINDOWS.urls.driver_settings, None);
        assert_eq!(WINDOWS.tray, TrayPlatform::Windows);
        assert_eq!(WINDOWS.target, TargetKind::DriveLetters);
        assert_eq!(WINDOWS.login_rule, Rule::WindowsProgram);
        const { assert!(!WINDOWS.tone_waits_for_rect) };
        const { assert!(WINDOWS.tone_follows_switch) };
        assert_eq!(WINDOWS.shortcut, ShortcutModifier::Control);
    }

    #[test]
    fn the_icon_is_the_notification_area_size_by_scale() {
        for (scale, mac, win) in [(1.0, 18, 16), (1.25, 18, 16), (1.5, 36, 32), (2.0, 36, 32)] {
            assert_eq!(MACOS.tray_icon.at(scale), mac, "{scale}");
            assert_eq!(WINDOWS.tray_icon.at(scale), win, "{scale}");
        }
    }

    #[test]
    fn every_tray_icon_side_is_a_size_the_glyph_draws() {
        for p in [MACOS, WINDOWS] {
            assert!(p.tray_icon.small < p.tray_icon.large);
        }
    }
}
