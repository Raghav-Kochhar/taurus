use std::path::PathBuf;
use std::time::Duration;

use reqwest::Url;
use reqwest::blocking::Client;
use sha1::{Digest, Sha1};

use crate::diagnostics::Diagnostics;
use crate::error::{AppError, Result};
use crate::peer::{PeerSessionSummary, VerifiedPiece};
use crate::torrent::{FileLayout, TorrentFile, TorrentMeta};

const WEBSEED_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct WebSeedClient {
    base_url: Url,
    http: Client,
}

impl WebSeedClient {
    pub fn new(url: &str) -> Result<Self> {
        let base_url = Url::parse(url).map_err(|err| AppError::UnsupportedWebSeed {
            url: url.to_owned(),
            message: err.to_string(),
        })?;
        match base_url.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(AppError::UnsupportedWebSeed {
                    url: url.to_owned(),
                    message: format!("unsupported scheme {scheme}"),
                });
            }
        }

        let http = Client::builder()
            .user_agent("torrent-cli/0.1")
            .timeout(WEBSEED_TIMEOUT)
            .build()
            .expect("web seed HTTP client should build");

        Ok(Self { base_url, http })
    }

    pub fn source_url(&self) -> &str {
        self.base_url.as_str()
    }

    pub fn fetch_piece(
        &self,
        meta: &TorrentMeta,
        piece_index: u32,
        diagnostics: Diagnostics,
    ) -> Result<VerifiedPiece> {
        let piece_size = meta.piece_size(piece_index)?;
        let expected_hash = meta.piece_hash(piece_index)?;
        let mut body = Vec::with_capacity(piece_size as usize);
        for request in build_piece_requests(meta, &self.base_url, piece_index)? {
            let range_value = format!("bytes={}-{}", request.start, request.end);
            diagnostics.emit(
                "webseed_request",
                format!(
                    "url={} piece={} range={} path={}",
                    request.url,
                    piece_index,
                    range_value,
                    request.relative_path.display()
                ),
            );
            let response = self
                .http
                .get(request.url.clone())
                .header(reqwest::header::RANGE, range_value)
                .send()
                .map_err(|source| AppError::WebSeedRequest {
                    url: request.url.to_string(),
                    source,
                })?;

            let status = response.status();
            if status != reqwest::StatusCode::PARTIAL_CONTENT && status != reqwest::StatusCode::OK {
                return Err(AppError::WebSeedHttpStatus {
                    url: request.url.to_string(),
                    status,
                });
            }

            let chunk = response
                .bytes()
                .map_err(|source| AppError::WebSeedRequest {
                    url: request.url.to_string(),
                    source,
                })?;
            if chunk.len() != request.expected_len {
                return Err(AppError::DownloadFailed(format!(
                    "web seed {} returned {} bytes for piece {} range but expected {}",
                    request.url,
                    chunk.len(),
                    piece_index,
                    request.expected_len
                )));
            }
            body.extend_from_slice(&chunk);
        }
        if body.len() != piece_size as usize {
            return Err(AppError::DownloadFailed(format!(
                "web seed {} assembled {} bytes for piece {} but expected {}",
                self.source_url(),
                body.len(),
                piece_index,
                piece_size
            )));
        }

        let actual_hash: [u8; 20] = Sha1::digest(&body).into();
        if actual_hash != expected_hash {
            return Err(AppError::DownloadFailed(format!(
                "web seed piece {} failed SHA-1 verification (expected {}, got {})",
                piece_index,
                hex::encode(expected_hash),
                hex::encode(actual_hash)
            )));
        }

        Ok(VerifiedPiece {
            session: PeerSessionSummary {
                addr: std::net::SocketAddr::from(([0, 0, 0, 0], 0)),
                remote_peer_id: [b'W'; 20],
                supports_extensions: false,
                choked: false,
                interested: false,
                sent_interested: false,
                peer_has_any_pieces: true,
                have_count: 0,
                bitfield_len: None,
                observed_messages: 0,
            },
            piece_index,
            data: body.to_vec(),
            block_count: 1,
        })
    }
}

struct PieceRequest {
    url: Url,
    relative_path: PathBuf,
    start: u64,
    end: u64,
    expected_len: usize,
}

fn build_piece_requests(
    meta: &TorrentMeta,
    base_url: &Url,
    piece_index: u32,
) -> Result<Vec<PieceRequest>> {
    let piece_offset = meta.piece_offset(piece_index)?;
    let piece_size = u64::from(meta.piece_size(piece_index)?);
    let piece_end = piece_offset
        .checked_add(piece_size)
        .ok_or_else(|| AppError::InvalidTorrent("piece range overflowed".into()))?;
    let mut requests = Vec::new();
    let mut global_offset = 0u64;

    match &meta.file_layout {
        FileLayout::SingleFile { length } => {
            let url = if base_url.path().ends_with('/') {
                append_segments(base_url, &[meta.name.as_str()])?
            } else {
                base_url.clone()
            };
            let end = piece_end.min(*length).saturating_sub(1);
            requests.push(PieceRequest {
                url,
                relative_path: PathBuf::from(&meta.name),
                start: piece_offset,
                end,
                expected_len: usize::try_from(end - piece_offset + 1)
                    .map_err(|_| AppError::InvalidTorrent("web seed range too large".into()))?,
            });
        }
        FileLayout::MultiFile { files } => {
            if !base_url.path().ends_with('/') {
                return Err(AppError::UnsupportedWebSeed {
                    url: base_url.to_string(),
                    message: "multi-file web seeds must use a directory-style base URL".into(),
                });
            }
            for file in files {
                let file_start = global_offset;
                let file_end = global_offset
                    .checked_add(file.length)
                    .ok_or_else(|| AppError::InvalidTorrent("file span overflowed".into()))?;
                if file_end <= piece_offset || file_start >= piece_end {
                    global_offset = file_end;
                    continue;
                }

                let request_start = piece_offset.max(file_start) - file_start;
                let request_end = piece_end.min(file_end) - file_start - 1;
                let url = resolve_multifile_url(base_url, &meta.name, file)?;
                requests.push(PieceRequest {
                    url,
                    relative_path: file.path.clone(),
                    start: request_start,
                    end: request_end,
                    expected_len: usize::try_from(request_end - request_start + 1)
                        .map_err(|_| AppError::InvalidTorrent("web seed range too large".into()))?,
                });
                global_offset = file_end;
            }
        }
    }

    Ok(requests)
}

fn resolve_multifile_url(base_url: &Url, torrent_name: &str, file: &TorrentFile) -> Result<Url> {
    let mut segments = Vec::new();
    segments.push(torrent_name.to_owned());
    for component in file.path.components() {
        segments.push(component.as_os_str().to_string_lossy().into_owned());
    }
    let refs = segments.iter().map(String::as_str).collect::<Vec<_>>();
    append_segments(base_url, &refs)
}

fn append_segments(base_url: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base_url.clone();
    let mut path_segments = url
        .path_segments_mut()
        .map_err(|_| AppError::UnsupportedWebSeed {
            url: base_url.to_string(),
            message: "web seed URL cannot be used as a base path".into(),
        })?;
    for segment in segments {
        path_segments.push(segment);
    }
    drop(path_segments);
    Ok(url)
}
