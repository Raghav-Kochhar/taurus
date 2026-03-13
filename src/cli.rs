use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "torrent-cli")]
#[command(about = "A barebones BitTorrent client implemented in Rust")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Download {
        /// Path to a .torrent file
        torrent: PathBuf,
        /// Directory where downloaded data will be written
        #[arg(short, long, default_value = ".")]
        out: PathBuf,
        /// Print interoperability diagnostics to stderr
        #[arg(long)]
        verbose: bool,
    },
}

pub fn parse() -> Cli {
    Cli::parse()
}
