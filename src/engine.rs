use std::fmt::Write as _;
use std::path::Path;

use crate::disk::{DiskWriter, OutputFile, WriteSummary};
use crate::error::{AppError, Result};
use crate::peer::{PeerSession, VerifiedPiece};
use crate::pieces::PieceTracker;
use crate::torrent::TorrentMeta;
use crate::tracker::TrackerResponse;

#[derive(Debug)]
pub struct EngineSummary {
    pub total_pieces: usize,
    pub completed_pieces: usize,
    pub output_path: String,
}

pub struct DownloadEngine<'a> {
    meta: &'a TorrentMeta,
    output: OutputFile,
    tracker: PieceTracker,
    sessions: Vec<PeerSession>,
}

impl<'a> DownloadEngine<'a> {
    pub fn new(
        meta: &'a TorrentMeta,
        tracker_response: &'a TrackerResponse,
        peer_id: [u8; 20],
        out_dir: &Path,
    ) -> Result<Self> {
        let output = DiskWriter::prepare_output(meta, out_dir)?;
        let mut sessions = Vec::new();
        let mut last_error = None;
        for addr in tracker_response.peers.iter().copied().take(8) {
            match PeerSession::connect(addr, meta, peer_id) {
                Ok(session) => sessions.push(session),
                Err(err) => last_error = Some(err),
            }
        }
        if sessions.is_empty() {
            let detail = last_error
                .map(|err| err.to_string())
                .unwrap_or_else(|| "tracker returned no connectable peers".into());
            return Err(AppError::DownloadFailed(format!(
                "failed to establish any reusable peer session: {detail}"
            )));
        }

        Ok(Self {
            meta,
            output,
            tracker: PieceTracker::new(meta),
            sessions,
        })
    }

    pub fn summary(&self) -> EngineSummary {
        EngineSummary {
            total_pieces: self.tracker.total_count(),
            completed_pieces: self.tracker.completed_count(),
            output_path: self.output.path.display().to_string(),
        }
    }

    pub fn render_progress(&self, piece: &VerifiedPiece, write_summary: &WriteSummary) -> String {
        let mut summary = String::new();
        let _ = writeln!(
            &mut summary,
            "piece_progress: {}/{}",
            self.tracker.completed_count() + 1,
            self.tracker.total_count()
        );
        let _ = writeln!(&mut summary, "{}", piece.render_summary());
        let _ = writeln!(&mut summary);
        let _ = writeln!(&mut summary, "{}", write_summary.render_summary());
        summary.trim_end().to_owned()
    }

    pub fn download_next_with_progress(&mut self) -> Result<Option<String>> {
        let Some(piece_index) = self.tracker.next_missing_piece() else {
            return Ok(None);
        };
        self.tracker.mark_in_progress(piece_index)?;
        let piece = match self.download_piece(piece_index) {
            Ok(piece) => piece,
            Err(err) => {
                self.tracker.reset_missing(piece_index)?;
                return Err(err);
            }
        };
        let write_summary = self.write_piece(&piece)?;
        self.tracker.mark_complete(piece_index)?;
        Ok(Some(self.render_progress(&piece, &write_summary)))
    }

    fn download_piece(&mut self, piece_index: u32) -> Result<VerifiedPiece> {
        let mut last_error = None;
        for session in &mut self.sessions {
            match session.download_piece(self.meta, piece_index) {
                Ok(piece) => return Ok(piece),
                Err(err) => last_error = Some(err),
            }
        }

        let detail = last_error
            .map(|err| err.to_string())
            .unwrap_or_else(|| "no peer returned the requested piece".into());
        Err(AppError::DownloadFailed(format!(
            "failed to download piece {piece_index}: {detail}"
        )))
    }

    fn write_piece(&self, piece: &VerifiedPiece) -> Result<WriteSummary> {
        DiskWriter::write_verified_piece(&self.output, self.meta, piece.piece_index, &piece.data)
    }
}

impl EngineSummary {
    pub fn render_summary(&self) -> String {
        format!(
            "download_complete: {}/{} pieces written\noutput_file: {}",
            self.completed_pieces, self.total_pieces, self.output_path
        )
    }
}
