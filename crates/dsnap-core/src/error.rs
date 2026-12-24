use std::path::PathBuf;

/// Errors produced by the dsnap engine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("i/o error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{0}")]
    Io2(#[from] std::io::Error),

    #[error("not a dsnap image (bad magic)")]
    BadMagic,

    #[error("unsupported image format version {found} (this build understands up to {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },

    #[error("image trailer is corrupt: {0}")]
    CorruptTrailer(String),

    #[error("image metadata is corrupt: {0}")]
    CorruptMetadata(String),

    #[error("block {index} failed its checksum: image is damaged")]
    BlockChecksum { index: u64 },

    #[error("this image is encrypted; a password is required")]
    PasswordRequired,

    #[error("wrong password, or the image is damaged")]
    BadPassword,

    #[error("decryption of block {index} failed")]
    DecryptFailed { index: u64 },

    #[error("unknown compression codec id {0}")]
    UnknownCodec(u32),

    #[error("target is too small: the image holds {needed} bytes but the target has {available}")]
    TargetTooSmall { needed: u64, available: u64 },

    #[error("differential image needs its parent (image id {parent}), which was not supplied")]
    ParentMissing { parent: String },

    #[error("parent image mismatch: this differential was built against {expected}, but {found} was given")]
    ParentMismatch { expected: String, found: String },

    #[error("block size mismatch: {a} vs {b}")]
    BlockSizeMismatch { a: u32, b: u32 },

    #[error(
        "the source is {source_size} bytes but the previous backup was of {parent} bytes; a \
             differential backup needs the same volume at the same size"
    )]
    SizeChanged { source_size: u64, parent: u64 },

    #[error("image part {0} is missing")]
    MissingPart(PathBuf),

    #[error("cancelled")]
    Cancelled,

    /// A restore that ended after it had begun to write.
    #[error(
        "{reason}\n{target} is INCOMPLETE: part of it was overwritten already, and it \
             cannot be used as it is. Restore again onto it."
    )]
    TargetIncomplete { target: PathBuf, reason: String },

    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn other(msg: impl Into<String>) -> Self {
        Error::Other(msg.into())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Attach a path to an io error.
pub(crate) trait IoPathExt<T> {
    fn path_ctx(self, p: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoPathExt<T> for std::io::Result<T> {
    fn path_ctx(self, p: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: p.into(),
            source,
        })
    }
}
