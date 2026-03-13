use std::net::TcpListener;
use std::process::ExitCode;

use torrent_cli::cli::{self, Command};
use torrent_cli::diagnostics::Diagnostics;
use torrent_cli::engine::DownloadEngine;
use torrent_cli::error::Result;
use torrent_cli::torrent::TorrentMeta;
use torrent_cli::tracker::{TrackerAnnounce, TrackerClient};

const DEFAULT_LISTEN_PORT: u16 = 6881;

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
        Command::Download {
            torrent,
            out,
            verbose,
        } => {
            let diagnostics = if verbose {
                Diagnostics::enabled()
            } else {
                Diagnostics::disabled()
            };
            let meta = TorrentMeta::from_file(&torrent)?;
            println!("{}", meta.render_summary(&torrent, &out));
            println!();

            let tracker = TrackerClient::new();
            let mut announce = TrackerAnnounce::for_torrent(&meta);
            announce.port = select_listen_port(diagnostics);
            let response =
                tracker.announce_startup_with_diagnostics(&meta, &announce, diagnostics)?;

            println!("{}", response.render_summary());

            if response.peers.is_empty() {
                diagnostics.emit(
                    "no_progress",
                    "tracker announce completed but returned zero peers; download cannot start",
                );
                println!();
                println!("peer_probe: skipped (tracker returned no peers)");
                return Ok(());
            }

            println!();
            println!("download_start: {} pieces", meta.piece_count());
            let mut engine =
                DownloadEngine::new_with_diagnostics(meta, &response, announce, &out, diagnostics)?;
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

fn select_listen_port(diagnostics: Diagnostics) -> u16 {
    for port in [DEFAULT_LISTEN_PORT, 0] {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(listener) => match listener.local_addr() {
                Ok(addr) => {
                    diagnostics.emit(
                        "listen_port_selected",
                        format!("requested_port={port} selected_port={}", addr.port()),
                    );
                    return addr.port();
                }
                Err(err) => {
                    diagnostics.emit(
                        "listen_port_probe_failure",
                        format!("requested_port={port} error={err}"),
                    );
                }
            },
            Err(err) => diagnostics.emit(
                "listen_port_probe_failure",
                format!("requested_port={port} error={err}"),
            ),
        }
    }

    diagnostics.emit(
        "listen_port_probe_failure",
        "falling back to tracker port=0 after bind probe failures",
    );
    0
}
