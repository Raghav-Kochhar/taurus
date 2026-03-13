use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;
use crate::wire::{Handshake, Message};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_INITIAL_MESSAGES: usize = 24;
const BLOCK_SIZE: u32 = 16 * 1024;
const PIPELINE_DEPTH: usize = 4;
const PIECE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
const BLOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const UNCHOKE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const AVAILABILITY_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone)]
pub struct PeerAvailability {
    bitfield: Option<Vec<u8>>,
    have_count: usize,
}

#[derive(Debug, Clone)]
pub struct PeerAvailabilitySnapshot {
    addr: SocketAddr,
    availability: PeerAvailability,
}

#[derive(Debug)]
pub struct PeerSessionSummary {
    pub addr: SocketAddr,
    pub remote_peer_id: [u8; 20],
    pub supports_extensions: bool,
    pub choked: bool,
    pub interested: bool,
    pub sent_interested: bool,
    pub peer_has_any_pieces: bool,
    pub have_count: usize,
    pub bitfield_len: Option<usize>,
    pub observed_messages: usize,
}

#[derive(Debug)]
pub struct VerifiedPiece {
    pub session: PeerSessionSummary,
    pub piece_index: u32,
    pub data: Vec<u8>,
    pub block_count: usize,
}

#[derive(Debug)]
pub enum PeerDownloadError {
    PieceUnavailable { piece_index: u32, detail: String },
    Retryable { piece_index: u32, detail: String },
    Fatal { piece_index: u32, detail: String },
}

pub struct PeerSession {
    addr: SocketAddr,
    stream: TcpStream,
    remote_peer_id: [u8; 20],
    supports_extensions: bool,
    choked: bool,
    interested: bool,
    sent_interested: bool,
    availability: PeerAvailability,
    observed_messages: usize,
}

impl PeerSession {
    pub fn connect(addr: SocketAddr, meta: &TorrentMeta, peer_id: [u8; 20]) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|source| AppError::PeerConnect { addr, source })?;
        Self::from_connected_stream(stream, meta, peer_id, true)
    }

    pub fn accept(stream: TcpStream, meta: &TorrentMeta, peer_id: [u8; 20]) -> Result<Self> {
        Self::from_connected_stream(stream, meta, peer_id, false)
    }

    pub fn has_piece(&self, piece_index: u32) -> bool {
        self.availability.has_piece(piece_index)
    }

    pub fn availability_snapshot(&self) -> PeerAvailabilitySnapshot {
        PeerAvailabilitySnapshot {
            addr: self.addr,
            availability: self.availability.clone(),
        }
    }

    pub fn download_piece(
        &mut self,
        meta: &TorrentMeta,
        piece_index: u32,
    ) -> std::result::Result<VerifiedPiece, PeerDownloadError> {
        if meta.piece_count() == 0 {
            return Err(PeerDownloadError::Fatal {
                piece_index,
                detail: "torrent contains zero pieces".into(),
            });
        }
        if !self.has_piece(piece_index) {
            self.refresh_until_piece_or_timeout(piece_index)
                .map_err(|err| classify_peer_error(piece_index, err))?;
        }
        if !self.has_piece(piece_index) {
            return Err(PeerDownloadError::PieceUnavailable {
                piece_index,
                detail: format!("peer never advertised piece {piece_index}"),
            });
        }

        self.ensure_interested()
            .map_err(|err| classify_peer_error(piece_index, err))?;
        self.ensure_unchoked(piece_index)
            .map_err(|err| classify_peer_error(piece_index, err))?;

        let piece_size = meta
            .piece_size(piece_index)
            .map_err(|err| classify_peer_error(piece_index, err))?;
        let expected_hash = meta
            .piece_hash(piece_index)
            .map_err(|err| classify_peer_error(piece_index, err))?;
        let mut block_count = 0usize;
        let mut next_request_begin = 0u32;
        let mut inflight = HashMap::new();
        let mut blocks = BTreeMap::new();
        let total_blocks = usize::try_from(piece_size.div_ceil(BLOCK_SIZE)).map_err(|_| {
            classify_peer_error(
                piece_index,
                AppError::DownloadFailed("piece block count overflowed".into()),
            )
        })?;
        let started_at = Instant::now();
        let mut last_progress = Instant::now();

        while blocks.len() < total_blocks {
            if started_at.elapsed() > PIECE_DOWNLOAD_TIMEOUT
                || last_progress.elapsed() > BLOCK_WAIT_TIMEOUT
            {
                return Err(PeerDownloadError::Retryable {
                    piece_index,
                    detail: format!("piece {piece_index} stalled while waiting for block progress"),
                });
            }

            while inflight.len() < PIPELINE_DEPTH && next_request_begin < piece_size {
                let request_length = (piece_size - next_request_begin).min(BLOCK_SIZE);
                Message::Request {
                    index: piece_index,
                    begin: next_request_begin,
                    length: request_length,
                }
                .write_to(&mut self.stream)
                .map_err(|err| {
                    classify_peer_error(
                        piece_index,
                        peer_protocol_error(self.addr, err.to_string()),
                    )
                })?;
                inflight.insert(next_request_begin, request_length);
                next_request_begin += request_length;
            }

            let (block_begin, block) = self
                .wait_for_piece_block(piece_index, &inflight)
                .map_err(|err| classify_peer_error(piece_index, err))?;
            let Some(request_length) = inflight.remove(&block_begin) else {
                return Err(PeerDownloadError::Retryable {
                    piece_index,
                    detail: format!("peer returned an unexpected block offset {block_begin}"),
                });
            };
            if block.len() != request_length as usize {
                return Err(PeerDownloadError::Retryable {
                    piece_index,
                    detail: format!(
                        "peer returned {} bytes for a {} byte request",
                        block.len(),
                        request_length
                    ),
                });
            }
            blocks.insert(block_begin, block);
            block_count += 1;
            last_progress = Instant::now();
        }

        let mut piece_data = Vec::with_capacity(piece_size as usize);
        for block in blocks.into_values() {
            piece_data.extend_from_slice(&block);
        }

        let actual_hash: [u8; 20] = Sha1::digest(&piece_data).into();
        if actual_hash != expected_hash {
            return Err(PeerDownloadError::Retryable {
                piece_index,
                detail: format!(
                    "piece {piece_index} failed SHA-1 verification (expected {}, got {})",
                    hex::encode(expected_hash),
                    hex::encode(actual_hash)
                ),
            });
        }

        Ok(VerifiedPiece {
            session: self.summary(),
            piece_index,
            data: piece_data,
            block_count,
        })
    }

    fn from_connected_stream(
        mut stream: TcpStream,
        meta: &TorrentMeta,
        peer_id: [u8; 20],
        outbound: bool,
    ) -> Result<Self> {
        let addr = stream
            .peer_addr()
            .map_err(|source| AppError::PeerProtocol {
                addr: SocketAddr::from(([0, 0, 0, 0], 0)),
                message: source.to_string(),
            })?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|source| AppError::PeerConnect { addr, source })?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|source| AppError::PeerConnect { addr, source })?;

        let handshake = if outbound {
            Handshake::new(meta.info_hash, peer_id)
                .write_to(&mut stream)
                .map_err(|err| AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                })?;
            Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
                addr,
                message: err.to_string(),
            })?
        } else {
            let handshake =
                Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                })?;
            Handshake::new(meta.info_hash, peer_id)
                .write_to(&mut stream)
                .map_err(|err| AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                })?;
            handshake
        };
        if handshake.info_hash != meta.info_hash {
            return Err(AppError::PeerProtocol {
                addr,
                message: "peer returned a different info_hash".into(),
            });
        }

        let mut session = Self {
            addr,
            stream,
            remote_peer_id: handshake.peer_id,
            supports_extensions: handshake.reserved[5] & 0x10 != 0,
            choked: true,
            interested: false,
            sent_interested: false,
            availability: PeerAvailability::default(),
            observed_messages: 0,
        };
        session.bootstrap()?;
        Ok(session)
    }

    fn bootstrap(&mut self) -> Result<()> {
        for _ in 0..MAX_INITIAL_MESSAGES {
            match Message::read_from(&mut self.stream) {
                Ok(message) => {
                    self.handle_message(message);
                    if self.availability.has_any_pieces() || !self.choked {
                        break;
                    }
                }
                Err(AppError::InvalidBencode(message))
                    if is_timeout_message(&message) || is_would_block_message(&message) =>
                {
                    break;
                }
                Err(err) => {
                    return Err(AppError::PeerProtocol {
                        addr: self.addr,
                        message: err.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn refresh_until_piece_or_timeout(&mut self, piece_index: u32) -> Result<()> {
        let deadline = Instant::now() + AVAILABILITY_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if self.has_piece(piece_index) {
                return Ok(());
            }
            match Message::read_from(&mut self.stream) {
                Ok(message) => self.handle_message(message),
                Err(AppError::InvalidBencode(message))
                    if is_timeout_message(&message) || is_would_block_message(&message) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(AppError::PeerProtocol {
                        addr: self.addr,
                        message: err.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    fn ensure_interested(&mut self) -> Result<()> {
        if self.sent_interested {
            return Ok(());
        }
        Message::Interested
            .write_to(&mut self.stream)
            .map_err(|err| AppError::PeerProtocol {
                addr: self.addr,
                message: err.to_string(),
            })?;
        self.sent_interested = true;
        Ok(())
    }

    fn ensure_unchoked(&mut self, piece_index: u32) -> Result<()> {
        if !self.choked {
            return Ok(());
        }
        let deadline = Instant::now() + UNCHOKE_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            match Message::read_from(&mut self.stream) {
                Ok(message) => {
                    self.handle_message(message);
                    if !self.choked {
                        return Ok(());
                    }
                }
                Err(AppError::InvalidBencode(message))
                    if is_timeout_message(&message) || is_would_block_message(&message) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(AppError::PeerProtocol {
                        addr: self.addr,
                        message: err.to_string(),
                    });
                }
            }
        }
        Err(AppError::PeerProtocol {
            addr: self.addr,
            message: format!(
                "peer did not unchoke before timeout for piece {piece_index} (peer_id={} messages_seen={} peer_has_any_pieces={} sent_interested={})",
                String::from_utf8_lossy(&self.remote_peer_id),
                self.observed_messages,
                self.availability.has_any_pieces(),
                self.sent_interested
            ),
        })
    }

    fn wait_for_piece_block(
        &mut self,
        piece_index: u32,
        inflight: &HashMap<u32, u32>,
    ) -> Result<(u32, Vec<u8>)> {
        let deadline = Instant::now() + BLOCK_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            match Message::read_from(&mut self.stream) {
                Ok(message) => match message {
                    Message::Piece {
                        index,
                        begin: block_begin,
                        block,
                    } => {
                        self.observed_messages += 1;
                        if index != piece_index {
                            return Err(AppError::PeerProtocol {
                                addr: self.addr,
                                message: format!("peer returned unexpected block piece {index}"),
                            });
                        }
                        let Some(request_length) = inflight.get(&block_begin).copied() else {
                            return Err(AppError::PeerProtocol {
                                addr: self.addr,
                                message: format!(
                                    "peer returned unexpected block (piece={index}, begin={block_begin})"
                                ),
                            });
                        };
                        if block.len() > request_length as usize {
                            return Err(AppError::PeerProtocol {
                                addr: self.addr,
                                message: format!(
                                    "peer returned block larger than requested: {} > {}",
                                    block.len(),
                                    request_length
                                ),
                            });
                        }
                        return Ok((block_begin, block));
                    }
                    other => self.handle_message(other),
                },
                Err(AppError::InvalidBencode(message))
                    if is_timeout_message(&message) || is_would_block_message(&message) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(AppError::PeerProtocol {
                        addr: self.addr,
                        message: err.to_string(),
                    });
                }
            }
        }
        Err(AppError::PeerProtocol {
            addr: self.addr,
            message: "did not receive requested block within message limit".into(),
        })
    }

    fn handle_message(&mut self, message: Message) {
        self.observed_messages += 1;
        match message {
            Message::KeepAlive => {}
            Message::Choke => self.choked = true,
            Message::Unchoke => self.choked = false,
            Message::Interested => self.interested = true,
            Message::NotInterested => self.interested = false,
            Message::Have(index) => self.availability.register_have(index),
            Message::Bitfield(bitfield) => self.availability.set_bitfield(bitfield),
            Message::Request { .. }
            | Message::Cancel { .. }
            | Message::Port(_)
            | Message::Extended { .. } => {}
            Message::Piece { .. } => {}
        }
    }

    fn summary(&self) -> PeerSessionSummary {
        PeerSessionSummary {
            addr: self.addr,
            remote_peer_id: self.remote_peer_id,
            supports_extensions: self.supports_extensions,
            choked: self.choked,
            interested: self.interested,
            sent_interested: self.sent_interested,
            peer_has_any_pieces: self.availability.has_any_pieces(),
            have_count: self.availability.have_count,
            bitfield_len: self.availability.bitfield.as_ref().map(Vec::len),
            observed_messages: self.observed_messages,
        }
    }
}

impl PeerAvailabilitySnapshot {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn has_piece(&self, piece_index: u32) -> bool {
        self.availability.has_piece(piece_index)
    }

    pub fn is_known(&self) -> bool {
        self.availability.bitfield.is_some() || self.availability.have_count > 0
    }
}

impl PeerAvailability {
    fn has_any_pieces(&self) -> bool {
        self.have_count > 0
            || self
                .bitfield
                .as_ref()
                .map(|bitfield| bitfield.iter().any(|byte| *byte != 0))
                .unwrap_or(false)
    }

    fn has_piece(&self, piece_index: u32) -> bool {
        if let Some(bitfield) = &self.bitfield {
            return bitfield_has_piece(bitfield, piece_index);
        }
        false
    }

    fn register_have(&mut self, piece_index: u32) {
        self.have_count += 1;
        if let Ok(byte_index) = usize::try_from(piece_index / 8) {
            let bit_index = (piece_index % 8) as u8;
            let bitfield = self.bitfield.get_or_insert_with(Vec::new);
            if bitfield.len() <= byte_index {
                bitfield.resize(byte_index + 1, 0);
            }
            bitfield[byte_index] |= 1 << (7 - bit_index);
        }
    }

    fn set_bitfield(&mut self, bitfield: Vec<u8>) {
        self.bitfield = Some(bitfield);
    }
}

impl PeerSessionSummary {
    pub fn render_summary(&self) -> String {
        let mut summary = String::new();
        let _ = writeln!(&mut summary, "peer: {}", self.addr);
        let _ = writeln!(
            &mut summary,
            "peer_id: {}",
            String::from_utf8_lossy(&self.remote_peer_id)
        );
        let _ = writeln!(
            &mut summary,
            "extension_protocol: {}",
            if self.supports_extensions {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            &mut summary,
            "peer_choking_us: {}",
            if self.choked { "yes" } else { "no" }
        );
        let _ = writeln!(
            &mut summary,
            "peer_interested: {}",
            if self.interested { "yes" } else { "no" }
        );
        let _ = writeln!(
            &mut summary,
            "sent_interested: {}",
            if self.sent_interested { "yes" } else { "no" }
        );
        let _ = writeln!(
            &mut summary,
            "peer_has_any_pieces: {}",
            if self.peer_has_any_pieces {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(
            &mut summary,
            "ready_for_requests: {}",
            if !self.choked && self.sent_interested {
                "yes"
            } else {
                "no"
            }
        );
        let _ = writeln!(&mut summary, "have_messages: {}", self.have_count);
        if let Some(bitfield_len) = self.bitfield_len {
            let _ = writeln!(&mut summary, "bitfield_bytes: {}", bitfield_len);
        }
        let _ = writeln!(
            &mut summary,
            "observed_messages: {}",
            self.observed_messages
        );
        summary.trim_end().to_owned()
    }
}

impl VerifiedPiece {
    pub fn render_summary(&self) -> String {
        let mut summary = self.session.render_summary();
        let _ = writeln!(&mut summary);
        let _ = writeln!(&mut summary, "piece_download: success");
        let _ = writeln!(&mut summary, "piece_index: {}", self.piece_index);
        let _ = writeln!(&mut summary, "piece_length: {}", self.data.len());
        let _ = writeln!(&mut summary, "piece_blocks: {}", self.block_count);
        let _ = writeln!(&mut summary, "piece_verified: yes");
        summary.trim_end().to_owned()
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

fn bitfield_has_piece(bitfield: &[u8], piece_index: u32) -> bool {
    let byte_index = (piece_index / 8) as usize;
    let bit_index = (piece_index % 8) as u8;
    bitfield
        .get(byte_index)
        .map(|byte| (byte & (1 << (7 - bit_index))) != 0)
        .unwrap_or(false)
}

fn peer_protocol_error(addr: SocketAddr, message: String) -> AppError {
    AppError::PeerProtocol { addr, message }
}

fn classify_peer_error(piece_index: u32, err: AppError) -> PeerDownloadError {
    match err {
        AppError::PeerProtocol { message, .. }
            if message.contains("never advertised piece")
                || message.contains("did not unchoke before timeout")
                || message.contains("timed out waiting for requested block")
                || message.contains("did not receive requested block within message limit")
                || message.contains("failed SHA-1 verification")
                || message.contains("unexpected block")
                || message.contains("block larger than requested")
                || message.contains("returned")
                || message.contains("piece index") =>
        {
            PeerDownloadError::Retryable {
                piece_index,
                detail: message,
            }
        }
        AppError::PeerProtocol { message, .. } => PeerDownloadError::Fatal {
            piece_index,
            detail: message,
        },
        other => PeerDownloadError::Fatal {
            piece_index,
            detail: other.to_string(),
        },
    }
}
