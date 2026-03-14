use std::io;
use std::path::PathBuf;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, AppError>;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("failed to read torrent file {path:?}: {source}")]
    ReadTorrentFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid torrent metadata: {0}")]
    InvalidTorrent(String),
    #[error("invalid magnet link: {0}")]
    InvalidMagnet(String),
    #[error("invalid bencode: {0}")]
    InvalidBencode(String),
    #[error("tracker URL is not supported: {0}")]
    UnsupportedTrackerUrl(String),
    #[error("failed to resolve tracker address for {url}: {message}")]
    TrackerResolve { url: String, message: String },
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
    #[error("UDP tracker protocol error for {url}: {message}")]
    UdpTrackerProtocol { url: String, message: String },
    #[error("all trackers failed: {details}")]
    AllTrackersFailed { details: String },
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
    #[error("unsupported torrent layout for disk output: {0}")]
    UnsupportedLayout(String),
    #[error("failed to prepare output path {path:?}: {source}")]
    PrepareOutputPath {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to write output file {path:?}: {source}")]
    WriteOutputFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("download failed: {0}")]
    DownloadFailed(String),
    #[error("metadata fetch failed: {0}")]
    MetadataFetchFailed(String),
    #[error("web seed {url} is unsupported: {message}")]
    UnsupportedWebSeed { url: String, message: String },
    #[error("failed to fetch from web seed {url}: {source}")]
    WebSeedRequest {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("web seed {url} returned HTTP {status}")]
    WebSeedHttpStatus {
        url: String,
        status: reqwest::StatusCode,
    },
}

impl AppError {
    pub fn is_timeout(&self) -> bool {
        matches!(
            self,
            Self::Io(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                )
        )
    }
}
