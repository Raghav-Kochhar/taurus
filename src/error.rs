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
    #[error("invalid bencode: {0}")]
    InvalidBencode(String),
    #[error("tracker URL is not supported: {0}")]
    UnsupportedTrackerUrl(String),
    #[error("failed to announce to tracker {url}: {source}")]
    TrackerRequest {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("tracker returned HTTP {status} for {url}")]
    TrackerHttpStatus {
        url: String,
        status: reqwest::StatusCode,
    },
    #[error("tracker reported failure: {0}")]
    TrackerFailure(String),
    #[error("failed to connect to peer {addr}: {source}")]
    PeerConnect {
        addr: std::net::SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("peer protocol error from {addr}: {message}")]
    PeerProtocol {
        addr: std::net::SocketAddr,
        message: String,
    },
}
