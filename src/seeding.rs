use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::diagnostics::Diagnostics;
use crate::disk::{DiskWriter, OutputLayout};
use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;
use crate::wire::{Handshake, Message};

const SEED_POLL_INTERVAL: Duration = Duration::from_millis(100);
const SEED_IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct SeedServer;

impl SeedServer {
    pub fn serve_for_duration(
        meta: TorrentMeta,
        out_dir: &Path,
        peer_id: [u8; 20],
        port: u16,
        duration: Duration,
        diagnostics: Diagnostics,
    ) -> Result<()> {
        let listener =
            TcpListener::bind(("0.0.0.0", port)).map_err(|source| AppError::PrepareOutputPath {
                path: out_dir.to_path_buf(),
                source,
            })?;
        Self::serve_with_listener(meta, out_dir, peer_id, listener, duration, diagnostics)
    }

    pub fn serve_with_listener(
        meta: TorrentMeta,
        out_dir: &Path,
        peer_id: [u8; 20],
        listener: TcpListener,
        duration: Duration,
        diagnostics: Diagnostics,
    ) -> Result<()> {
        listener
            .set_nonblocking(true)
            .map_err(|source| AppError::PrepareOutputPath {
                path: out_dir.to_path_buf(),
                source,
            })?;
        diagnostics.emit(
            "seed_listener_bound",
            format!(
                "addr={}",
                listener
                    .local_addr()
                    .map(|addr| addr.to_string())
                    .unwrap_or_else(|_| "<unknown>".into())
            ),
        );

        let meta = Arc::new(meta);
        let output = Arc::new(DiskWriter::prepare_output(&meta, out_dir)?);
        let deadline = Instant::now() + duration;
        let mut handles = Vec::new();

        while Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, addr)) => {
                    diagnostics.emit("seed_peer_connected", format!("addr={addr}"));
                    let meta = Arc::clone(&meta);
                    let output = Arc::clone(&output);
                    handles.push(thread::spawn(move || {
                        let _ = serve_peer(stream, meta, output, peer_id, diagnostics);
                    }));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(SEED_POLL_INTERVAL);
                }
                Err(err) => {
                    diagnostics.emit("seed_listener_error", err.to_string());
                    thread::sleep(SEED_POLL_INTERVAL);
                }
            }
        }

        for handle in handles {
            let _ = handle.join();
        }

        diagnostics.emit(
            "seed_server_complete",
            format!("duration_s={:.1}", duration.as_secs_f64()),
        );
        Ok(())
    }
}

fn serve_peer(
    mut stream: TcpStream,
    meta: Arc<TorrentMeta>,
    output: Arc<OutputLayout>,
    peer_id: [u8; 20],
    diagnostics: Diagnostics,
) -> Result<()> {
    let addr = stream
        .peer_addr()
        .map_err(|source| AppError::PeerProtocol {
            addr: std::net::SocketAddr::from(([0, 0, 0, 0], 0)),
            message: source.to_string(),
        })?;
    stream
        .set_read_timeout(Some(SEED_IO_TIMEOUT))
        .map_err(|source| AppError::PeerConnect { addr, source })?;
    stream
        .set_write_timeout(Some(SEED_IO_TIMEOUT))
        .map_err(|source| AppError::PeerConnect { addr, source })?;

    let handshake = Handshake::read_from(&mut stream).map_err(|err| AppError::PeerProtocol {
        addr,
        message: err.to_string(),
    })?;
    if handshake.info_hash != meta.info_hash {
        return Err(AppError::PeerProtocol {
            addr,
            message: "peer requested a different info_hash".into(),
        });
    }

    Handshake::new(meta.info_hash, peer_id)
        .write_to(&mut stream)
        .map_err(|err| AppError::PeerProtocol {
            addr,
            message: err.to_string(),
        })?;

    Message::Bitfield(full_bitfield(meta.piece_count())).write_to(&mut stream)?;

    loop {
        match Message::read_from(&mut stream) {
            Ok(Message::Interested) => {
                Message::Unchoke.write_to(&mut stream)?;
            }
            Ok(Message::Request {
                index,
                begin,
                length,
            }) => {
                let piece = DiskWriter::read_piece(&output, &meta, index)?;
                let begin = usize::try_from(begin).map_err(|_| AppError::PeerProtocol {
                    addr,
                    message: "request begin overflowed usize".into(),
                })?;
                let length = usize::try_from(length).map_err(|_| AppError::PeerProtocol {
                    addr,
                    message: "request length overflowed usize".into(),
                })?;
                let end = begin
                    .checked_add(length)
                    .ok_or_else(|| AppError::PeerProtocol {
                        addr,
                        message: "request range overflowed".into(),
                    })?;
                if end > piece.len() {
                    return Err(AppError::PeerProtocol {
                        addr,
                        message: format!("peer requested out-of-range block for piece {index}"),
                    });
                }
                Message::Piece {
                    index,
                    begin: begin as u32,
                    block: piece[begin..end].to_vec(),
                }
                .write_to(&mut stream)?;
                diagnostics.emit(
                    "seed_request_served",
                    format!("addr={addr} piece={index} begin={} length={length}", begin),
                );
            }
            Ok(
                Message::KeepAlive
                | Message::NotInterested
                | Message::Have(_)
                | Message::Bitfield(_)
                | Message::Cancel { .. }
                | Message::Port(_)
                | Message::Choke
                | Message::Unchoke
                | Message::Piece { .. }
                | Message::Extended { .. },
            ) => {}
            Err(err) if err.is_timeout() => {
                break;
            }
            Err(err) => {
                diagnostics.emit("seed_peer_error", format!("addr={addr} error={err}"));
                break;
            }
        }
    }

    Ok(())
}

fn full_bitfield(piece_count: usize) -> Vec<u8> {
    let mut bitfield = vec![0_u8; piece_count.div_ceil(8)];
    for piece_index in 0..piece_count {
        let byte_index = piece_index / 8;
        let bit_index = (piece_index % 8) as u8;
        bitfield[byte_index] |= 1 << (7 - bit_index);
    }
    bitfield
}
