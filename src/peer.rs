use std::fmt::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;
use crate::wire::{Handshake, Message};
use sha1::{Digest, Sha1};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_INITIAL_MESSAGES: usize = 24;
const BLOCK_SIZE: u32 = 16 * 1024;

#[derive(Debug)]
pub struct PeerSessionSummary {
    pub addr: SocketAddr,
    pub remote_peer_id: [u8; 20],
    pub supports_extensions: bool,
    pub choked: bool,
    pub interested: bool,
    pub sent_interested: bool,
    pub ready_for_requests: bool,
    pub peer_has_any_pieces: bool,
    pub have_count: usize,
    pub bitfield_len: Option<usize>,
    pub observed_messages: usize,
}

#[derive(Debug)]
pub struct PieceDownloadSummary {
    pub session: PeerSessionSummary,
    pub piece_index: u32,
    pub piece_length: usize,
    pub block_count: usize,
    pub piece_verified: bool,
}

pub struct PeerClient;

impl PeerClient {
    pub fn connect_and_download_first_piece(
        addr: SocketAddr,
        meta: &TorrentMeta,
        peer_id: [u8; 20],
    ) -> Result<PieceDownloadSummary> {
        if meta.piece_count() == 0 {
            return Err(AppError::InvalidTorrent(
                "torrent contains zero pieces".into(),
            ));
        }

        let piece_index = 0_u32;
        let piece_size = meta.piece_size(piece_index)?;
        let expected_hash = meta.piece_hash(piece_index)?;
        let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|source| AppError::PeerConnect { addr, source })?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|source| AppError::PeerConnect { addr, source })?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|source| AppError::PeerConnect { addr, source })?;

        Handshake::new(meta.info_hash, peer_id)
            .write_to(&mut stream)
            .map_err(|err| AppError::PeerProtocol {
                addr,
                message: err.to_string(),
            })?;

        let handshake =
            Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
                addr,
                message: err.to_string(),
            })?;
        if handshake.info_hash != meta.info_hash {
            return Err(AppError::PeerProtocol {
                addr,
                message: "peer returned a different info_hash".into(),
            });
        }

        let mut session = PeerSessionSummary {
            addr,
            remote_peer_id: handshake.peer_id,
            supports_extensions: handshake.reserved[5] & 0x10 != 0,
            choked: true,
            interested: false,
            sent_interested: false,
            ready_for_requests: false,
            peer_has_any_pieces: false,
            have_count: 0,
            bitfield_len: None,
            observed_messages: 0,
        };
        let mut peer_has_piece_zero = false;

        for _ in 0..MAX_INITIAL_MESSAGES {
            match Message::read_from(&mut stream) {
                Ok(message) => {
                    session.observed_messages += 1;
                    match message {
                        Message::KeepAlive => {}
                        Message::Choke => session.choked = true,
                        Message::Unchoke => session.choked = false,
                        Message::Interested => session.interested = true,
                        Message::NotInterested => session.interested = false,
                        Message::Have(index) => {
                            session.have_count += 1;
                            session.peer_has_any_pieces = true;
                            if index == piece_index {
                                peer_has_piece_zero = true;
                            }
                        }
                        Message::Bitfield(bitfield) => {
                            session.peer_has_any_pieces = bitfield.iter().any(|byte| *byte != 0);
                            session.bitfield_len = Some(bitfield.len());
                            peer_has_piece_zero = bitfield_has_piece(&bitfield, piece_index);
                        }
                        Message::Request { .. }
                        | Message::Piece { .. }
                        | Message::Cancel { .. }
                        | Message::Port(_) => {}
                    }

                    if !session.sent_interested && peer_has_piece_zero {
                        Message::Interested.write_to(&mut stream).map_err(|err| {
                            AppError::PeerProtocol {
                                addr,
                                message: err.to_string(),
                            }
                        })?;
                        session.sent_interested = true;
                    }

                    if session.sent_interested && !session.choked && peer_has_piece_zero {
                        session.ready_for_requests = true;
                        let mut piece_data = Vec::with_capacity(piece_size as usize);
                        let mut block_count = 0_usize;

                        let mut begin = 0_u32;
                        while begin < piece_size {
                            let request_length = (piece_size - begin).min(BLOCK_SIZE);
                            Message::Request {
                                index: piece_index,
                                begin,
                                length: request_length,
                            }
                            .write_to(&mut stream)
                            .map_err(|err| AppError::PeerProtocol {
                                addr,
                                message: err.to_string(),
                            })?;

                            let block = wait_for_piece_block(
                                &mut stream,
                                addr,
                                piece_index,
                                begin,
                                request_length,
                                &mut session,
                            )?;
                            if block.len() != request_length as usize {
                                return Err(AppError::PeerProtocol {
                                    addr,
                                    message: format!(
                                        "peer returned {} bytes for a {} byte request",
                                        block.len(),
                                        request_length
                                    ),
                                });
                            }

                            piece_data.extend_from_slice(&block);
                            block_count += 1;
                            begin += request_length;
                        }

                        let actual_hash: [u8; 20] = Sha1::digest(&piece_data).into();
                        if actual_hash != expected_hash {
                            return Err(AppError::PeerProtocol {
                                addr,
                                message: format!(
                                    "piece {piece_index} failed SHA-1 verification (expected {}, got {})",
                                    hex::encode(expected_hash),
                                    hex::encode(actual_hash)
                                ),
                            });
                        }

                        return Ok(PieceDownloadSummary {
                            session,
                            piece_index,
                            piece_length: piece_data.len(),
                            block_count,
                            piece_verified: true,
                        });
                    }
                }
                Err(AppError::InvalidBencode(message))
                    if is_timeout_message(&message) || is_would_block_message(&message) =>
                {
                    break;
                }
                Err(err) => {
                    return Err(AppError::PeerProtocol {
                        addr,
                        message: err.to_string(),
                    });
                }
            }
        }

        if !peer_has_piece_zero {
            return Err(AppError::PeerProtocol {
                addr,
                message: "peer never advertised piece 0".into(),
            });
        }

        if !session.sent_interested {
            return Err(AppError::PeerProtocol {
                addr,
                message: "client never sent interested before timeout".into(),
            });
        }

        Err(AppError::PeerProtocol {
            addr,
            message: "peer did not unchoke before timeout".into(),
        })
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
            if self.ready_for_requests { "yes" } else { "no" }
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

impl PieceDownloadSummary {
    pub fn render_summary(&self) -> String {
        let mut summary = self.session.render_summary();
        let _ = writeln!(&mut summary);
        let _ = writeln!(&mut summary, "piece_download: success");
        let _ = writeln!(&mut summary, "piece_index: {}", self.piece_index);
        let _ = writeln!(&mut summary, "piece_length: {}", self.piece_length);
        let _ = writeln!(&mut summary, "piece_blocks: {}", self.block_count);
        let _ = writeln!(
            &mut summary,
            "piece_verified: {}",
            if self.piece_verified { "yes" } else { "no" }
        );
        summary.trim_end().to_owned()
    }
}

fn is_timeout_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("timed out")
}

fn is_would_block_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("would block")
}

fn bitfield_has_piece(bitfield: &[u8], piece_index: u32) -> bool {
    let byte_index = (piece_index / 8) as usize;
    let bit_index = (piece_index % 8) as u8;
    bitfield
        .get(byte_index)
        .map(|byte| (byte & (1 << (7 - bit_index))) != 0)
        .unwrap_or(false)
}

fn wait_for_piece_block(
    stream: &mut TcpStream,
    addr: SocketAddr,
    piece_index: u32,
    begin: u32,
    request_length: u32,
    session: &mut PeerSessionSummary,
) -> Result<Vec<u8>> {
    for _ in 0..MAX_INITIAL_MESSAGES {
        match Message::read_from(stream) {
            Ok(message) => {
                session.observed_messages += 1;
                match message {
                    Message::KeepAlive => {}
                    Message::Choke => session.choked = true,
                    Message::Unchoke => session.choked = false,
                    Message::Interested => session.interested = true,
                    Message::NotInterested => session.interested = false,
                    Message::Have(index) => {
                        session.have_count += 1;
                        session.peer_has_any_pieces = true;
                        if index == piece_index {
                            session.ready_for_requests = !session.choked;
                        }
                    }
                    Message::Bitfield(bitfield) => {
                        session.peer_has_any_pieces = bitfield.iter().any(|byte| *byte != 0);
                        session.bitfield_len = Some(bitfield.len());
                    }
                    Message::Piece {
                        index,
                        begin: block_begin,
                        block,
                    } => {
                        if index != piece_index || block_begin != begin {
                            return Err(AppError::PeerProtocol {
                                addr,
                                message: format!(
                                    "peer returned unexpected block (piece={index}, begin={block_begin})"
                                ),
                            });
                        }

                        if block.len() > request_length as usize {
                            return Err(AppError::PeerProtocol {
                                addr,
                                message: format!(
                                    "peer returned block larger than requested: {} > {}",
                                    block.len(),
                                    request_length
                                ),
                            });
                        }

                        return Ok(block);
                    }
                    Message::Request { .. } | Message::Cancel { .. } | Message::Port(_) => {}
                }
            }
            Err(AppError::InvalidBencode(message))
                if is_timeout_message(&message) || is_would_block_message(&message) =>
            {
                return Err(AppError::PeerProtocol {
                    addr,
                    message: "timed out waiting for requested block".into(),
                });
            }
            Err(err) => {
                return Err(AppError::PeerProtocol {
                    addr,
                    message: err.to_string(),
                });
            }
        }
    }

    Err(AppError::PeerProtocol {
        addr,
        message: "did not receive requested block within message limit".into(),
    })
}
