use std::collections::HashSet;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use data_encoding::BASE32_NOPAD;
use reqwest::Url;
use reqwest::blocking::Client;
use sha1::{Digest, Sha1};

use crate::bencode::parse_value_prefix;
use crate::diagnostics::Diagnostics;
use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;
use crate::tracker::{TrackerAnnounce, TrackerClient, TrackerResponse};
use crate::wire::{Handshake, Message};

const METADATA_BLOCK_SIZE: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const METADATA_PIECE_RETRIES_PER_PEER: usize = 2;

#[derive(Debug, Clone)]
pub struct MagnetLink {
    pub info_hash: [u8; 20],
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub exact_sources: Vec<String>,
}

#[derive(Debug)]
pub struct MagnetBootstrap {
    pub meta: TorrentMeta,
    pub announce: TrackerAnnounce,
    pub tracker_response: TrackerResponse,
}

#[derive(Debug)]
struct MetadataHandshake {
    ut_metadata_id: u8,
    metadata_size: usize,
}

struct MetadataPeerConnection {
    addr: SocketAddr,
    stream: TcpStream,
    handshake: MetadataHandshake,
}

impl MagnetLink {
    pub fn parse(uri: &str) -> Result<Self> {
        let url = Url::parse(uri)
            .map_err(|_| AppError::InvalidMagnet("magnet URI could not be parsed".into()))?;
        if url.scheme() != "magnet" {
            return Err(AppError::InvalidMagnet(
                "URI must use the magnet scheme".into(),
            ));
        }

        let mut info_hash = None;
        let mut display_name = None;
        let mut trackers = Vec::new();
        let mut seen_trackers = HashSet::new();
        let mut web_seeds = Vec::new();
        let mut seen_web_seeds = HashSet::new();
        let mut exact_sources = Vec::new();
        let mut seen_exact_sources = HashSet::new();

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" if info_hash.is_none() => {
                    info_hash = Some(parse_exact_topic(value.as_ref())?);
                }
                "dn" if display_name.is_none() => {
                    if !value.is_empty() {
                        display_name = Some(value.into_owned());
                    }
                }
                "tr" => {
                    let tracker = value.trim();
                    if !tracker.is_empty() && seen_trackers.insert(tracker.to_owned()) {
                        trackers.push(tracker.to_owned());
                    }
                }
                "ws" => {
                    let web_seed = value.trim();
                    if !web_seed.is_empty() && seen_web_seeds.insert(web_seed.to_owned()) {
                        web_seeds.push(web_seed.to_owned());
                    }
                }
                "xs" => {
                    let exact_source = value.trim();
                    if !exact_source.is_empty()
                        && seen_exact_sources.insert(exact_source.to_owned())
                    {
                        exact_sources.push(exact_source.to_owned());
                    }
                }
                _ => {}
            }
        }

        let info_hash = info_hash.ok_or_else(|| {
            AppError::InvalidMagnet("magnet URI must include xt=urn:btih:<info-hash>".into())
        })?;

        Ok(Self {
            info_hash,
            display_name,
            trackers,
            web_seeds,
            exact_sources,
        })
    }

    pub fn render_summary(&self, out_dir: &std::path::Path) -> String {
        let name = self
            .display_name
            .clone()
            .unwrap_or_else(|| hex::encode(self.info_hash));
        format!(
            "magnet: {}\noutput: {}\ninfo_hash: {}\ndisplay_name: {}\ntracker_count: {}\nweb_seed_count: {}\nexact_source_count: {}",
            name,
            out_dir.display(),
            hex::encode(self.info_hash),
            name,
            self.trackers.len(),
            self.web_seeds.len(),
            self.exact_sources.len()
        )
    }

    pub fn bootstrap(
        &self,
        tracker: &TrackerClient,
        listen_port: u16,
        diagnostics: Diagnostics,
    ) -> Result<MagnetBootstrap> {
        if let Some(mut meta) = self.fetch_exact_source_metadata(diagnostics)? {
            meta.trackers = merge_unique(&self.trackers, &meta.trackers);
            meta.announce = meta.trackers.first().cloned().unwrap_or_else(String::new);
            meta.web_seeds = merge_unique(&self.web_seeds, &meta.web_seeds);
            let mut announce = TrackerAnnounce::for_torrent(&meta);
            announce.port = listen_port;

            let tracker_response = if meta.trackers.is_empty() {
                TrackerResponse {
                    interval: None,
                    peers: Vec::new(),
                    successful_trackers: Vec::new(),
                    failures: Vec::new(),
                }
            } else {
                match tracker.announce_startup_trackers_with_diagnostics(
                    &meta.trackers,
                    &announce,
                    diagnostics,
                ) {
                    Ok(response) => response,
                    Err(err) if !meta.web_seeds.is_empty() => {
                        diagnostics.emit(
                            "magnet_tracker_bootstrap_skipped",
                            format!("continuing with exact source/web seeds after tracker failure: {err}"),
                        );
                        TrackerResponse {
                            interval: None,
                            peers: Vec::new(),
                            successful_trackers: Vec::new(),
                            failures: vec![err.to_string()],
                        }
                    }
                    Err(err) => return Err(err),
                }
            };

            return Ok(MagnetBootstrap {
                meta,
                announce,
                tracker_response,
            });
        }

        if self.trackers.is_empty() {
            return Err(AppError::InvalidMagnet(
                "magnet downloads currently require at least one tr= tracker URL or a usable xs= exact source".into(),
            ));
        }

        let mut announce = TrackerAnnounce::for_info_hash(self.info_hash);
        announce.port = listen_port;
        let tracker_response = tracker.announce_startup_trackers_with_diagnostics(
            &self.trackers,
            &announce,
            diagnostics,
        )?;

        if tracker_response.peers.is_empty() {
            return Err(AppError::MetadataFetchFailed(
                "magnet tracker bootstrap returned zero peers".into(),
            ));
        }

        let info_bytes = fetch_info_bytes(
            self.info_hash,
            announce.peer_id,
            &tracker_response.peers,
            diagnostics,
        )?;
        let meta = TorrentMeta::from_info_bytes(&info_bytes, &self.trackers, &self.web_seeds)?;
        if meta.info_hash != self.info_hash {
            return Err(AppError::MetadataFetchFailed(
                "peer metadata did not match the magnet info hash".into(),
            ));
        }
        announce.left = meta.total_length;

        Ok(MagnetBootstrap {
            meta,
            announce,
            tracker_response,
        })
    }

    fn fetch_exact_source_metadata(&self, diagnostics: Diagnostics) -> Result<Option<TorrentMeta>> {
        if self.exact_sources.is_empty() {
            return Ok(None);
        }

        let http = Client::builder()
            .user_agent("torrent-cli/0.1")
            .timeout(Duration::from_secs(15))
            .build()
            .expect("magnet exact source client should build");

        let mut failures = Vec::new();
        for source in &self.exact_sources {
            diagnostics.emit("magnet_exact_source_attempt", format!("url={source}"));
            let parsed = match Url::parse(source) {
                Ok(url) => url,
                Err(err) => {
                    failures.push(format!("{source}: {err}"));
                    continue;
                }
            };
            match parsed.scheme() {
                "http" | "https" => {}
                scheme => {
                    failures.push(format!("{source}: unsupported scheme {scheme}"));
                    continue;
                }
            }

            let response = match http.get(parsed.clone()).send() {
                Ok(response) => response,
                Err(err) => {
                    failures.push(format!("{source}: {err}"));
                    continue;
                }
            };
            let status = response.status();
            if !status.is_success() {
                failures.push(format!("{source}: HTTP {status}"));
                continue;
            }

            let body = match response.bytes() {
                Ok(body) => body,
                Err(err) => {
                    failures.push(format!("{source}: {err}"));
                    continue;
                }
            };
            let meta = match TorrentMeta::from_bytes(&body) {
                Ok(meta) => meta,
                Err(err) => {
                    failures.push(format!("{source}: {err}"));
                    continue;
                }
            };
            if meta.info_hash != self.info_hash {
                failures.push(format!("{source}: exact source info hash mismatch"));
                continue;
            }

            diagnostics.emit(
                "magnet_exact_source_success",
                format!(
                    "url={source} name={} trackers={}",
                    meta.name,
                    meta.trackers.len()
                ),
            );
            return Ok(Some(meta));
        }

        diagnostics.emit(
            "magnet_exact_source_failure",
            format!("all exact sources failed: {}", failures.join("; ")),
        );
        Ok(None)
    }
}

fn parse_exact_topic(value: &str) -> Result<[u8; 20]> {
    let Some(hash) = value.strip_prefix("urn:btih:") else {
        return Err(AppError::InvalidMagnet(
            "xt must use urn:btih:<info-hash>".into(),
        ));
    };

    let decoded = match hash.len() {
        40 => hex::decode(hash)
            .map_err(|_| AppError::InvalidMagnet("hex btih hash is malformed".into()))?,
        32 => BASE32_NOPAD
            .decode(hash.as_bytes())
            .map_err(|_| AppError::InvalidMagnet("base32 btih hash is malformed".into()))?,
        _ => {
            return Err(AppError::InvalidMagnet(
                "btih hash must be 40 hex or 32 base32 characters".into(),
            ));
        }
    };

    if decoded.len() != 20 {
        return Err(AppError::InvalidMagnet(
            "btih hash must decode to 20 bytes".into(),
        ));
    }

    let mut info_hash = [0_u8; 20];
    info_hash.copy_from_slice(&decoded);
    Ok(info_hash)
}

fn merge_unique(primary: &[String], secondary: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for value in primary.iter().chain(secondary.iter()) {
        let trimmed = value.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            merged.push(trimmed.to_owned());
        }
    }
    merged
}

fn fetch_info_bytes(
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    peers: &[SocketAddr],
    diagnostics: Diagnostics,
) -> Result<Vec<u8>> {
    let mut failures = Vec::new();
    let mut metadata_size = None;
    let mut piece_count = 0usize;
    let mut pieces = Vec::<Option<Vec<u8>>>::new();

    for piece_index in 0usize.. {
        if metadata_size.is_some() && piece_index >= piece_count {
            break;
        }

        let mut piece_downloaded = false;
        for peer in peers {
            diagnostics.emit(
                "magnet_peer_attempt",
                format!("peer={peer} piece={piece_index}"),
            );
            match connect_metadata_peer(*peer, info_hash, peer_id, metadata_size, diagnostics) {
                Ok(mut connection) => {
                    if metadata_size.is_none() {
                        metadata_size = Some(connection.handshake.metadata_size);
                        piece_count = connection
                            .handshake
                            .metadata_size
                            .div_ceil(METADATA_BLOCK_SIZE);
                        pieces.resize(piece_count, None);
                    }
                    match request_metadata_piece(&mut connection, piece_index as i64, diagnostics) {
                        Ok(block) => {
                            diagnostics.emit(
                                "magnet_peer_success",
                                format!(
                                    "peer={} piece={} metadata_bytes={}",
                                    peer,
                                    piece_index,
                                    block.len()
                                ),
                            );
                            pieces[piece_index] = Some(block);
                            piece_downloaded = true;
                            break;
                        }
                        Err(err) => {
                            diagnostics.emit(
                                "magnet_peer_failure",
                                format!("peer={peer} piece={piece_index} error={err}"),
                            );
                            failures.push(format!("{peer} piece {piece_index}: {err}"));
                        }
                    }
                }
                Err(err) => {
                    diagnostics.emit(
                        "magnet_peer_failure",
                        format!("peer={peer} piece={piece_index} error={err}"),
                    );
                    failures.push(format!("{peer} piece {piece_index}: {err}"));
                }
            }
        }

        if metadata_size.is_none() {
            break;
        }
        if !piece_downloaded {
            return Err(AppError::MetadataFetchFailed(format!(
                "failed to fetch metadata piece {} from any peer: {}",
                piece_index,
                failures.join("; ")
            )));
        }
    }

    let metadata_size = metadata_size.ok_or_else(|| {
        AppError::MetadataFetchFailed(format!(
            "failed to fetch metadata from any peer: {}",
            failures.join("; ")
        ))
    })?;
    let mut metadata = Vec::with_capacity(metadata_size);
    for (piece_index, piece) in pieces.into_iter().enumerate() {
        let piece = piece.ok_or_else(|| {
            AppError::MetadataFetchFailed(format!("metadata piece {} was not fetched", piece_index))
        })?;
        metadata.extend_from_slice(&piece);
    }
    metadata.truncate(metadata_size);
    let actual_hash: [u8; 20] = Sha1::digest(&metadata).into();
    if actual_hash != info_hash {
        return Err(AppError::MetadataFetchFailed(format!(
            "metadata SHA-1 mismatch after multi-peer fetch (expected {}, got {})",
            hex::encode(info_hash),
            hex::encode(actual_hash)
        )));
    }

    Ok(metadata)
}

fn connect_metadata_peer(
    addr: SocketAddr,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
    expected_metadata_size: Option<usize>,
    diagnostics: Diagnostics,
) -> Result<MetadataPeerConnection> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|source| AppError::PeerConnect { addr, source })?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|source| AppError::PeerConnect { addr, source })?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|source| AppError::PeerConnect { addr, source })?;

    Handshake::new(info_hash, peer_id)
        .write_to(&mut stream)
        .map_err(|err| AppError::PeerProtocol {
            addr,
            message: err.to_string(),
        })?;
    let handshake = Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
        addr,
        message: err.to_string(),
    })?;
    if handshake.info_hash != info_hash {
        return Err(AppError::PeerProtocol {
            addr,
            message: "peer returned a different info_hash".into(),
        });
    }
    if handshake.reserved[5] & 0x10 == 0 {
        return Err(AppError::MetadataFetchFailed(format!(
            "peer {addr} does not support the extension protocol"
        )));
    }

    Message::Extended {
        ext_id: 0,
        payload: encode_extension_handshake(),
    }
    .write_to(&mut stream)
    .map_err(|err| AppError::PeerProtocol {
        addr,
        message: err.to_string(),
    })?;

    let metadata_handshake = wait_for_metadata_handshake(&mut stream, addr, diagnostics)?;
    let _ = Message::Interested.write_to(&mut stream);
    if let Some(expected_size) = expected_metadata_size
        && metadata_handshake.metadata_size != expected_size
    {
        return Err(AppError::MetadataFetchFailed(format!(
            "peer {addr} reported metadata size {} but expected {}",
            metadata_handshake.metadata_size, expected_size
        )));
    }
    diagnostics.emit(
        "magnet_metadata_handshake",
        format!(
            "peer={addr} ut_metadata_id={} metadata_size={}",
            metadata_handshake.ut_metadata_id, metadata_handshake.metadata_size
        ),
    );

    Ok(MetadataPeerConnection {
        addr,
        stream,
        handshake: metadata_handshake,
    })
}

fn wait_for_metadata_handshake(
    stream: &mut TcpStream,
    addr: SocketAddr,
    diagnostics: Diagnostics,
) -> Result<MetadataHandshake> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    while Instant::now() < deadline {
        match Message::read_from(stream) {
            Ok(Message::Extended { ext_id: 0, payload }) => {
                let handshake = parse_extension_handshake(&payload)?;
                return Ok(handshake);
            }
            Ok(other) => diagnostics.emit(
                "magnet_metadata_wait",
                format!("peer={addr} message={}", describe_message(&other)),
            ),
            Err(AppError::InvalidBencode(message)) if is_timeout_message(&message) => continue,
            Err(AppError::InvalidBencode(message)) if is_would_block_message(&message) => continue,
            Err(err) => {
                return Err(AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                });
            }
        }
    }

    Err(AppError::MetadataFetchFailed(format!(
        "peer {addr} did not send an extension handshake in time"
    )))
}

fn wait_for_metadata_piece(
    stream: &mut TcpStream,
    addr: SocketAddr,
    ut_metadata_id: u8,
    requested_piece: i64,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + METADATA_TIMEOUT;
    while Instant::now() < deadline {
        match Message::read_from(stream) {
            Ok(Message::Extended { ext_id, payload }) if ext_id == ut_metadata_id => {
                let (value, consumed) = parse_value_prefix(&payload)?;
                let header = value.as_dict().ok_or_else(|| {
                    AppError::MetadataFetchFailed(
                        "extended metadata response was not a dictionary".into(),
                    )
                })?;
                let msg_type = header.get_required_int(b"msg_type")?;
                let piece = header.get_required_int(b"piece")?;
                if piece != requested_piece {
                    continue;
                }
                match msg_type {
                    1 => return Ok(payload[consumed..].to_vec()),
                    2 => {
                        return Err(AppError::MetadataFetchFailed(format!(
                            "peer {addr} rejected metadata piece {requested_piece}"
                        )));
                    }
                    other => {
                        return Err(AppError::MetadataFetchFailed(format!(
                            "peer {addr} returned unknown metadata msg_type {other}"
                        )));
                    }
                }
            }
            Ok(_) => {}
            Err(AppError::InvalidBencode(message)) if is_timeout_message(&message) => continue,
            Err(AppError::InvalidBencode(message)) if is_would_block_message(&message) => continue,
            Err(err) => {
                return Err(AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                });
            }
        }
    }

    Err(AppError::MetadataFetchFailed(format!(
        "peer {addr} did not return metadata piece {requested_piece} in time"
    )))
}

fn request_metadata_piece(
    connection: &mut MetadataPeerConnection,
    piece_index: i64,
    diagnostics: Diagnostics,
) -> Result<Vec<u8>> {
    let mut last_error = None;
    for attempt in 0..METADATA_PIECE_RETRIES_PER_PEER {
        diagnostics.emit(
            "magnet_metadata_request",
            format!(
                "peer={} piece={} attempt={}",
                connection.addr,
                piece_index,
                attempt + 1
            ),
        );
        Message::Extended {
            ext_id: connection.handshake.ut_metadata_id,
            payload: encode_metadata_request(piece_index),
        }
        .write_to(&mut connection.stream)
        .map_err(|err| AppError::PeerProtocol {
            addr: connection.addr,
            message: err.to_string(),
        })?;

        match wait_for_metadata_piece(
            &mut connection.stream,
            connection.addr,
            connection.handshake.ut_metadata_id,
            piece_index,
        ) {
            Ok(block) => return Ok(block),
            Err(err) => {
                diagnostics.emit(
                    "magnet_metadata_request_failure",
                    format!(
                        "peer={} piece={} attempt={} error={}",
                        connection.addr,
                        piece_index,
                        attempt + 1,
                        err
                    ),
                );
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        AppError::MetadataFetchFailed(format!(
            "peer {} did not return metadata piece {}",
            connection.addr, piece_index
        ))
    }))
}

fn parse_extension_handshake(payload: &[u8]) -> Result<MetadataHandshake> {
    let (value, _) = parse_value_prefix(payload)?;
    let dict = value.as_dict().ok_or_else(|| {
        AppError::MetadataFetchFailed("extension handshake payload was not a dictionary".into())
    })?;
    let m = dict.get_required_dict(b"m")?;
    let ut_metadata_id = u8::try_from(m.get_required_int(b"ut_metadata")?)
        .map_err(|_| AppError::MetadataFetchFailed("ut_metadata ID must fit into u8".into()))?;
    let metadata_size = usize::try_from(dict.get_required_int(b"metadata_size")?)
        .map_err(|_| AppError::MetadataFetchFailed("metadata_size must fit into usize".into()))?;
    Ok(MetadataHandshake {
        ut_metadata_id,
        metadata_size,
    })
}

fn encode_extension_handshake() -> Vec<u8> {
    bencode_dict(vec![(
        b"m".to_vec(),
        bencode_dict(vec![(b"ut_metadata".to_vec(), bencode_int(1))]),
    )])
}

fn encode_metadata_request(piece: i64) -> Vec<u8> {
    bencode_dict(vec![
        (b"msg_type".to_vec(), bencode_int(0)),
        (b"piece".to_vec(), bencode_int(piece)),
    ])
}

fn bencode_int(value: i64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
}

fn bencode_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut encoded = format!("{}:", bytes.len()).into_bytes();
    encoded.extend_from_slice(bytes);
    encoded
}

fn bencode_dict(mut entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let mut encoded = vec![b'd'];
    for (key, value) in entries {
        encoded.extend_from_slice(&bencode_bytes(&key));
        encoded.extend_from_slice(&value);
    }
    encoded.push(b'e');
    encoded
}

fn describe_message(message: &Message) -> &'static str {
    match message {
        Message::KeepAlive => "keepalive",
        Message::Choke => "choke",
        Message::Unchoke => "unchoke",
        Message::Interested => "interested",
        Message::NotInterested => "not_interested",
        Message::Have(_) => "have",
        Message::Bitfield(_) => "bitfield",
        Message::Request { .. } => "request",
        Message::Piece { .. } => "piece",
        Message::Cancel { .. } => "cancel",
        Message::Port(_) => "port",
        Message::Extended { .. } => "extended",
    }
}

fn is_timeout_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("timed out")
}

fn is_would_block_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("would block") || lower.contains("resource temporarily unavailable")
}

#[cfg(test)]
mod tests {
    use super::MagnetLink;

    #[test]
    fn parses_hex_and_tracker_params() {
        let link = MagnetLink::parse(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=sample&tr=http://tracker.test/announce&tr=udp://tracker.test:80/announce&ws=https://cdn.test/file&xs=https://cdn.test/file.torrent",
        )
        .unwrap();

        assert_eq!(
            hex::encode(link.info_hash),
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(link.display_name.as_deref(), Some("sample"));
        assert_eq!(link.trackers.len(), 2);
        assert_eq!(link.web_seeds, vec!["https://cdn.test/file".to_string()]);
        assert_eq!(
            link.exact_sources,
            vec!["https://cdn.test/file.torrent".to_string()]
        );
    }

    #[test]
    fn parses_base32_btih() {
        let link =
            MagnetLink::parse("magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH").unwrap();
        assert_eq!(
            hex::encode(link.info_hash),
            "0123456789abcdef0123456789abcdef01234567"
        );
    }
}
