//! Start at login: the LaunchAgent the App writes (D24).

/// Whether the App starts at login, as the Settings toggle shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The login plist is there.
    On,
    /// It isn't.
    Off,
    /// This build can't own the login item; the reason is shown (D31).
    Unavailable(String),
}
