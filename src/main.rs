use std::net::TcpListener;
use std::process::ExitCode;
use std::time::Duration;

use torrent_cli::cli::{self, Command};
use torrent_cli::diagnostics::Diagnostics;
use torrent_cli::engine::DownloadEngine;
use torrent_cli::error::Result;
use torrent_cli::magnet::MagnetLink;
use torrent_cli::seeding::SeedServer;
use torrent_cli::torrent::TorrentMeta;
use torrent_cli::tracker::{TrackerAnnounce, TrackerClient};

const DEFAULT_LISTEN_PORT: u16 = 6881;

struct DownloadBootstrap {
    response: torrent_cli::tracker::TrackerResponse,
    announce: TrackerAnnounce,
    inbound_listener: Option<TcpListener>,
}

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
            seed_seconds,
            verbose,
        } => run_torrent_download(torrent, out, seed_seconds, verbose)?,
        Command::Magnet {
            uri,
            out,
            seed_seconds,
            verbose,
        } => run_magnet_download(&uri, out, seed_seconds, verbose)?,
    }

    Ok(())
}

fn run_torrent_download(
    torrent: std::path::PathBuf,
    out: std::path::PathBuf,
    seed_seconds: u64,
    verbose: bool,
) -> Result<()> {
    let diagnostics = diagnostics_for(verbose);
    let meta = TorrentMeta::from_file(&torrent)?;
    println!("{}", meta.render_summary(&torrent, &out));
    println!();

    let tracker = TrackerClient::new();
    let mut announce = TrackerAnnounce::for_torrent(&meta);
    let (listen_port, inbound_listener) = reserve_listen_socket(diagnostics);
    announce.port = listen_port;
    let response = tracker.announce_startup_with_diagnostics(&meta, &announce, diagnostics)?;

    run_download_flow(
        meta,
        DownloadBootstrap {
            response,
            announce,
            inbound_listener,
        },
        out,
        seed_seconds,
        diagnostics,
        Some(torrent.as_path()),
    )
}

fn run_magnet_download(
    uri: &str,
    out: std::path::PathBuf,
    seed_seconds: u64,
    verbose: bool,
) -> Result<()> {
    let diagnostics = diagnostics_for(verbose);
    let tracker = TrackerClient::new();
    let magnet = MagnetLink::parse(uri)?;
    let (listen_port, inbound_listener) = reserve_listen_socket(diagnostics);
    println!("{}", magnet.render_summary(&out));
    println!();

    let bootstrap = magnet.bootstrap(&tracker, listen_port, diagnostics)?;
    println!("{}", bootstrap.tracker_response.render_summary());

    run_download_flow(
        bootstrap.meta,
        DownloadBootstrap {
            response: bootstrap.tracker_response,
            announce: bootstrap.announce,
            inbound_listener,
        },
        out,
        seed_seconds,
        diagnostics,
        None,
    )
}

fn run_download_flow(
    meta: TorrentMeta,
    bootstrap: DownloadBootstrap,
    out: std::path::PathBuf,
    seed_seconds: u64,
    diagnostics: Diagnostics,
    torrent_path: Option<&std::path::Path>,
) -> Result<()> {
    let seeding_meta = meta.clone();
    let seed_port = bootstrap.announce.port;
    let seed_peer_id = bootstrap.announce.peer_id;

    if bootstrap.response.peers.is_empty() {
        diagnostics.emit(
            "no_progress",
            "tracker announce completed but returned zero peers; continuing with any web seeds or inbound peers",
        );
        println!();
        println!("peer_probe: tracker returned zero peers");
    }

    println!();
    if let Some(path) = torrent_path {
        diagnostics.emit("download_mode", format!("torrent={}", path.display()));
    } else {
        diagnostics.emit("download_mode", "magnet bootstrap complete");
    }
    println!("download_start: {} pieces", meta.piece_count());
    let mut engine = DownloadEngine::new_with_reserved_listener(
        meta,
        &bootstrap.response,
        bootstrap.announce,
        &out,
        bootstrap.inbound_listener,
        diagnostics,
    )?;
    engine.download_with_progress(|progress| {
        println!();
        println!("{progress}");
    })?;

    println!();
    println!("{}", engine.summary().render_summary());
    drop(engine);

    if seed_seconds > 0 {
        println!();
        println!(
            "seeding_start: port={} duration={}s",
            seed_port, seed_seconds
        );
        SeedServer::serve_for_duration(
            seeding_meta,
            &out,
            seed_peer_id,
            seed_port,
            Duration::from_secs(seed_seconds),
            diagnostics,
        )?;
        println!("seeding_complete: duration={}s", seed_seconds);
    }

    Ok(())
}

fn diagnostics_for(verbose: bool) -> Diagnostics {
    if verbose {
        Diagnostics::enabled()
    } else {
        Diagnostics::disabled()
    }
}

fn reserve_listen_socket(diagnostics: Diagnostics) -> (u16, Option<TcpListener>) {
    for port in [DEFAULT_LISTEN_PORT, 0] {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(listener) => match listener.local_addr() {
                Ok(addr) => {
                    diagnostics.emit(
                        "listen_port_selected",
                        format!("requested_port={port} selected_port={}", addr.port()),
                    );
                    return (addr.port(), Some(listener));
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
        "failed to reserve an inbound listener; falling back to tracker port=0",
    );
    (0, None)
}
