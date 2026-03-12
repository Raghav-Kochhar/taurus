use std::io;
use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("failed to read torrent file {path:?}: {source}")]
    ReadTorrentFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid torrent metadata: {0}")]
    InvalidTorrent(String),
}
