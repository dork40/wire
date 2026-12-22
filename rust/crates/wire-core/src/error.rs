pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("directory: {0}")]
    Refused(String),
    #[error("SAFETY WARNING: {0}'s identity key changed; connection refused")]
    IdentityChanged(String),
    #[error("SAFETY WARNING: directory identity changed; connection refused")]
    DirectoryChanged,
    #[error("wrong password or damaged identity")]
    WrongPassword,
    #[error("{0} is damaged or belongs to another account; it was left untouched")]
    Damaged(String),
    /// Capture, encoder, decoder or window, already in words for people.
    #[error("{0}")]
    Media(String),
    #[error("connection closed")]
    Closed,
    #[error("timed out")]
    Timeout,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
