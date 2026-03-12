use std::process::ExitCode;

use torrent_cli::cli::{self, Command};
use torrent_cli::engine::DownloadEngine;
use torrent_cli::error::Result;
use torrent_cli::torrent::TorrentMeta;
use torrent_cli::tracker::{TrackerAnnounce, TrackerClient};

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
            println!("download_start: {} pieces", meta.piece_count());
            let mut engine = DownloadEngine::new(meta, &response, announce.peer_id, &out)?;
            engine.download_with_progress(|progress| {
                println!();
                println!("{progress}");
            })?;

            println!();
            println!("{}", engine.summary().render_summary());
        }
    }

    Ok(())
}
