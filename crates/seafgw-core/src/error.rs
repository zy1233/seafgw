use thiserror::Error;

/// Errors of the core library. Adapters map them to errno with
/// [`Error::errno`].
#[derive(Debug, Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    #[error("already exists")]
    Exists,
    #[error("not a directory")]
    NotDir,
    #[error("is a directory")]
    IsDir,
    #[error("directory not empty")]
    NotEmpty,
    #[error("permission denied")]
    PermissionDenied,
    #[error("read-only library or file")]
    ReadOnly,
    #[error("cross-library rename")]
    CrossDevice,
    #[error("file is locked by another user")]
    Locked,
    #[error("out of quota")]
    NoQuota,
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error("name too long")]
    NameTooLong,
    #[error("token rejected by server")]
    Unauthorized,
    #[error("object format: {0}")]
    Format(String),
    #[error("server: {0}")]
    Server(String),
    #[error("http: {0}")]
    Http(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn errno(&self) -> i32 {
        match self {
            Error::NotFound => libc::ENOENT,
            Error::Exists => libc::EEXIST,
            Error::NotDir => libc::ENOTDIR,
            Error::IsDir => libc::EISDIR,
            Error::NotEmpty => libc::ENOTEMPTY,
            Error::PermissionDenied | Error::Unauthorized => libc::EACCES,
            // Windows shows "access denied" for EACCES; EROFS shows as
            // "media write protected", which confuses users.
            Error::ReadOnly => libc::EACCES,
            Error::CrossDevice => libc::EXDEV,
            // Samba maps ETXTBSY to NT_STATUS_SHARING_VIOLATION.
            Error::Locked => libc::ETXTBSY,
            Error::NoQuota => libc::EDQUOT,
            Error::Invalid(_) => libc::EINVAL,
            Error::NameTooLong => libc::ENAMETOOLONG,
            Error::Io(e) => e.raw_os_error().unwrap_or(libc::EIO),
            _ => libc::EIO,
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Http(e.to_string())
    }
}
