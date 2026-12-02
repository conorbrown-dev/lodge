use std::path::PathBuf;

/// Every failure the core can report. Backends wrap their platform errors in
/// `Error::Backend` so the CLI can print one kind of error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("no VM named '{0}' (run `lodge list` to see your VMs)")]
    NotFound(String),
    #[error("a VM named '{0}' already exists")]
    AlreadyExists(String),
    #[error("VM '{0}' is running; stop it first")]
    Running(String),
    #[error("this host can't run VMs: {0}")]
    Unsupported(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("couldn't read settings file {path}: {message}")]
    BadConfigFile { path: PathBuf, message: String },
    #[error("couldn't write settings: {0}")]
    TomlWrite(#[from] toml::ser::Error),
    #[error("couldn't read settings: {0}")]
    TomlRead(#[from] toml::de::Error),
    #[error("{0}")]
    Backend(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Small helper so I/O errors always say what we were doing.
pub trait IoContext<T> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T> {
        self.map_err(|source| Error::Io {
            context: context(),
            source,
        })
    }
}
