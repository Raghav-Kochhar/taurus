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
        }
    }

    Ok(())
}
