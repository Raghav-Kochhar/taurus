mod bencode;
mod cli;
mod disk;
mod engine;
mod error;
mod peer;
mod pieces;
mod torrent;
mod tracker;
mod wire;

use std::process::ExitCode;

use cli::Command;
use disk::DiskWriter;
use error::{AppError, Result};
use peer::PeerClient;
use torrent::TorrentMeta;
use tracker::{TrackerAnnounce, TrackerClient};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = cli::parse();

    match cli.command {
        Command::Download { torrent, out } => {
            let meta = TorrentMeta::from_file(&torrent)?;
            println!("{}", meta.render_summary(&torrent, &out));
            println!();

            let tracker = TrackerClient::new();
            let announce = TrackerAnnounce::for_torrent(&meta);
            let response = tracker.announce(&meta.announce, &announce)?;

            println!("{}", response.render_summary());

            if response.peers.is_empty() {
                println!();
                println!("peer_probe: skipped (tracker returned no peers)");
                return Ok(());
            }

            println!();
            let output = DiskWriter::prepare_output(&meta, &out)?;
            println!("download_start: {} pieces", meta.piece_count());

            for piece_index_usize in 0..meta.piece_count() {
                let piece_index = u32::try_from(piece_index_usize)
                    .map_err(|_| AppError::DownloadFailed("piece index overflowed u32".into()))?;
                let mut last_error = None;
                let mut downloaded_piece = None;

                for peer_addr in response.peers.iter().copied() {
                    match PeerClient::connect_and_download_piece(
                        peer_addr,
                        &meta,
                        piece_index,
                        announce.peer_id,
                    ) {
                        Ok(piece) => {
                            downloaded_piece = Some(piece);
                            break;
                        }
                        Err(err) => {
                            last_error = Some(err);
                        }
                    }
                }

                let piece = downloaded_piece.ok_or_else(|| {
                    let detail = last_error
                        .map(|err| err.to_string())
                        .unwrap_or_else(|| "no peer returned the requested piece".into());
                    AppError::DownloadFailed(format!(
                        "failed to download piece {piece_index}: {detail}"
                    ))
                })?;
                let write_summary = DiskWriter::write_verified_piece(
                    &output,
                    &meta,
                    piece.piece_index,
                    &piece.data,
                )?;

                println!();
                println!(
                    "piece_progress: {}/{}",
                    piece_index_usize + 1,
                    meta.piece_count()
                );
                println!("{}", piece.render_summary());
                println!();
                println!("{}", write_summary.render_summary());
            }

            println!();
            println!("download_complete: {} pieces written", meta.piece_count());
        }
    }

    Ok(())
}
