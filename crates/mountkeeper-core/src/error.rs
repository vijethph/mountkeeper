use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("mount parse error: {0}")]
    MountParse(String),
    #[error("not found: {0}")]
    NotFound(PathBuf),
    #[error("refused by safety rule: {0}")]
    Refused(String),
    #[error("scan stalled: {0}")]
    Stalled(String),
    #[error("partial scan: {0}")]
    Partial(String),
    #[error("cache error: {0}")]
    Cache(String),
    #[error("journal corrupt, actions stopped: {0}")]
    JournalCorrupt(String),
    #[error("refusing to run actions as root")]
    RootRefused,
    #[error("read-only session cannot write")]
    ReadOnly,
    #[error("operation already exists: {0}")]
    AlreadyExists(PathBuf),
    #[error("cache locked by another process: {0}")]
    Locked(String),
}

impl Error {
    /// Stable machine code for bindings (`mountkeeperError.code`).
    pub fn code(&self) -> &'static str {
        match self {
            Error::Io(_) => "io",
            Error::MountParse(_) => "mount_parse",
            Error::NotFound(_) => "not_found",
            Error::Refused(_) | Error::RootRefused | Error::ReadOnly => "refused",
            Error::Stalled(_) => "stalled",
            Error::Partial(_) => "partial",
            Error::Cache(_) => "cache",
            Error::JournalCorrupt(_) => "journal_corrupt",
            Error::AlreadyExists(_) => "already_exists",
            Error::Locked(_) => "locked",
        }
    }
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Error::Refused(_) | Error::RootRefused | Error::ReadOnly
        )
    }
}

pub type Result<T> = std::result::Result<T, Error>;
