use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;

use crate::bencode::parse_root_dict;
use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;

const DEFAULT_PORT: u16 = 6881;
const NUM_WANT: u32 = 30;

#[derive(Debug)]
pub struct TrackerAnnounce {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub compact: bool,
    pub event: Option<&'static str>,
    pub numwant: u32,
}

#[derive(Debug)]
pub struct TrackerResponse {
    pub interval: Option<u32>,
    pub peers: Vec<SocketAddr>,
}

pub struct TrackerClient {
    http: Client,
}

impl TrackerAnnounce {
    pub fn for_torrent(meta: &TorrentMeta) -> Self {
        Self {
            info_hash: meta.info_hash,
            peer_id: build_peer_id(),
            port: DEFAULT_PORT,
            uploaded: 0,
            downloaded: 0,
            left: meta.total_length,
            compact: true,
            event: Some("started"),
            numwant: NUM_WANT,
        }
    }
}

impl TrackerResponse {
    pub fn render_summary(&self) -> String {
        let mut summary = String::new();
        let _ = writeln!(&mut summary, "tracker_peers: {}", self.peers.len());
        if let Some(interval) = self.interval {
            let _ = writeln!(&mut summary, "tracker_interval: {interval}s");
        }
        if let Some(peer) = self.peers.first() {
            let _ = writeln!(&mut summary, "first_peer: {peer}");
        }

        summary.trim_end().to_owned()
    }
}

impl TrackerClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .user_agent("torrent-cli/0.1")
            .build()
            .expect("tracker HTTP client should build");
        Self { http }
    }

    pub fn announce(
        &self,
        announce_url: &str,
        request: &TrackerAnnounce,
    ) -> Result<TrackerResponse> {
        if !announce_url.starts_with("http://") && !announce_url.starts_with("https://") {
            return Err(AppError::UnsupportedTrackerUrl(announce_url.to_owned()));
        }

        let url = build_announce_url(announce_url, request);
        let response = self
            .http
            .get(&url)
            .send()
            .map_err(|source| AppError::TrackerRequest {
                url: announce_url.to_owned(),
                source,
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(AppError::TrackerHttpStatus {
                url: announce_url.to_owned(),
                status,
            });
        }

        let body = response
            .bytes()
            .map_err(|source| AppError::TrackerRequest {
                url: announce_url.to_owned(),
                source,
            })?;
        parse_tracker_response(&body)
    }
}

fn parse_tracker_response(body: &[u8]) -> Result<TrackerResponse> {
    let root = parse_root_dict(body)?;

    if let Some(failure) = root
        .get(b"failure reason")
        .and_then(|value| value.as_bytes())
    {
        let message = String::from_utf8_lossy(failure).into_owned();
        return Err(AppError::TrackerFailure(message));
    }

    let interval = root
        .get_int(b"interval")
        .map(|value| {
            u32::try_from(value).map_err(|_| {
                AppError::InvalidBencode("tracker interval must be a non-negative u32".into())
            })
        })
        .transpose()?;

    let peers = match root.get(b"peers") {
        Some(peers) if peers.as_bytes().is_some() => {
            parse_compact_peers(peers.as_bytes().unwrap())?
        }
        Some(peers) if peers.as_list().is_some() => parse_peer_list(peers.as_list().unwrap())?,
        Some(_) => {
            return Err(AppError::InvalidBencode(
                "tracker peers field must be compact bytes or a list".into(),
            ));
        }
        None => {
            return Err(AppError::InvalidBencode(
                "tracker response missing peers field".into(),
            ));
        }
    };

    Ok(TrackerResponse { interval, peers })
}

fn parse_compact_peers(raw: &[u8]) -> Result<Vec<SocketAddr>> {
    if raw.len() % 6 != 0 {
        return Err(AppError::InvalidBencode(
            "compact peer list length must be a multiple of 6".into(),
        ));
    }

    Ok(raw
        .chunks_exact(6)
        .map(|chunk| {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            SocketAddr::V4(SocketAddrV4::new(ip, port))
        })
        .collect())
}

fn parse_peer_list(entries: &[crate::bencode::Bencode<'_>]) -> Result<Vec<SocketAddr>> {
    let mut peers = Vec::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        let dict = entry.as_dict().ok_or_else(|| {
            AppError::InvalidBencode(format!("tracker peers[{index}] must be a dictionary"))
        })?;
        let ip_bytes = dict.get_required_bytes(b"ip")?;
        let port_raw = dict.get_required_int(b"port")?;
        let port = u16::try_from(port_raw).map_err(|_| {
            AppError::InvalidBencode(format!("tracker peers[{index}].port must fit u16"))
        })?;

        let ip_text = String::from_utf8_lossy(ip_bytes);
        let peer: SocketAddr = format!("{ip_text}:{port}").parse().map_err(|_| {
            AppError::InvalidBencode(format!("tracker peers[{index}] has invalid address"))
        })?;
        peers.push(peer);
    }

    Ok(peers)
}

fn build_announce_url(base_url: &str, request: &TrackerAnnounce) -> String {
    let separator = if base_url.contains('?') { '&' } else { '?' };
    format!(
        "{base_url}{separator}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact={}&event={}&numwant={}",
        percent_encode_bytes(&request.info_hash),
        percent_encode_bytes(&request.peer_id),
        request.port,
        request.uploaded,
        request.downloaded,
        request.left,
        if request.compact { 1 } else { 0 },
        request.event.unwrap_or(""),
        request.numwant,
    )
}

fn percent_encode_bytes(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 3);
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => {
                encoded.push(char::from(*byte));
            }
            _ => {
                let _ = write!(&mut encoded, "%{:02X}", byte);
            }
        }
    }
    encoded
}

fn build_peer_id() -> [u8; 20] {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let process_id = std::process::id();
    let raw = format!("-TC0001-{millis:012x}{process_id:04x}");
    let mut peer_id = [b'0'; 20];
    for (index, byte) in raw.bytes().take(20).enumerate() {
        peer_id[index] = byte;
    }
    peer_id
}
