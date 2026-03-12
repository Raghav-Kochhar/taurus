use std::fmt::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::error::{AppError, Result};
use crate::wire::{Handshake, Message};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_INITIAL_MESSAGES: usize = 24;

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

pub struct PeerClient;

impl PeerClient {
    pub fn connect_and_probe(
        addr: SocketAddr,
        info_hash: [u8; 20],
        peer_id: [u8; 20],
    ) -> Result<PeerSessionSummary> {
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

        let handshake =
            Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
                addr,
                message: err.to_string(),
            })?;
        if handshake.info_hash != info_hash {
            return Err(AppError::PeerProtocol {
                addr,
                message: "peer returned a different info_hash".into(),
            });
        }

        let mut summary = PeerSessionSummary {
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

        let mut sent_interested = false;
        for _ in 0..MAX_INITIAL_MESSAGES {
            match Message::read_from(&mut stream) {
                Ok(message) => {
                    summary.observed_messages += 1;
                    match message {
                        Message::KeepAlive => {}
                        Message::Choke => summary.choked = true,
                        Message::Unchoke => summary.choked = false,
                        Message::Interested => summary.interested = true,
                        Message::NotInterested => summary.interested = false,
                        Message::Have(_) => {
                            summary.have_count += 1;
                            summary.peer_has_any_pieces = true;
                        }
                        Message::Bitfield(bitfield) => {
                            summary.peer_has_any_pieces = bitfield.iter().any(|byte| *byte != 0);
                            summary.bitfield_len = Some(bitfield.len());
                        }
                        Message::Request { .. }
                        | Message::Piece { .. }
                        | Message::Cancel { .. }
                        | Message::Port(_) => {}
                    }

                    if !sent_interested && summary.peer_has_any_pieces {
                        Message::Interested.write_to(&mut stream).map_err(|err| {
                            AppError::PeerProtocol {
                                addr,
                                message: err.to_string(),
                            }
                        })?;
                        sent_interested = true;
                        summary.sent_interested = true;
                    }

                    if sent_interested && !summary.choked {
                        summary.ready_for_requests = true;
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
                        addr,
                        message: err.to_string(),
                    });
                }
            }
        }

        Ok(summary)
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

fn is_timeout_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("timed out")
}

fn is_would_block_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("would block")
}
