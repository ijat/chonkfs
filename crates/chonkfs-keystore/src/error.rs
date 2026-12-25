//! Why a saved key can't be kept or used.

/// A failure of the computer's key store, or of the question asked before it.
/// None of them ever removes anything.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyStoreError {
    /// This computer or this session can't keep a key or can't ask; the text
    /// says why.
    #[error("{0}")]
    Unavailable(String),
    /// No item of that name is stored here.
    #[error("no key is saved on this computer")]
    Missing,
    /// The person closed the question.
    #[error("the request was cancelled")]
    Cancelled,
    /// Nobody answered in time.
    #[error("nothing was answered in time{note}")]
    TimedOut {
        /// What the person still has to do, if anything.
        note: &'static str,
    },
    /// The system would not hand out the item (a denied dialog, a wrong
    /// password).
    #[error("the system refused to hand out the saved key")]
    Refused,
    /// Another failure the system reported.
    #[error("{0}")]
    Os(String),
}

/// The result of a key store call.
pub type Result<T> = std::result::Result<T, KeyStoreError>;
