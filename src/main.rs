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
use error::Result;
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

            let mut last_error = None;
            for peer_addr in response.peers.iter().copied().take(5) {
                match PeerClient::connect_and_download_first_piece(
                    peer_addr,
                    &meta,
                    announce.peer_id,
                ) {
                    Ok(summary) => {
                        println!();
                        println!("{}", summary.render_summary());
                        return Ok(());
                    }
                    Err(err) => {
                        last_error = Some(err);
                    }
                }
            }

            println!();
            println!("piece_download: no reachable peer completed the first piece download");
            if let Some(err) = last_error {
                println!("last_peer_error: {err}");
            }
        }
    }

    Ok(())
}
