use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;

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

pub struct DownloadEngine {
    meta: Arc<TorrentMeta>,
    output: OutputFile,
    tracker: PieceTracker,
    sessions: Vec<PeerSession>,
}

enum WorkerCommand {
    Download(u32),
    Shutdown,
}

struct WorkerResult {
    worker_id: usize,
    piece_index: u32,
    result: std::result::Result<VerifiedPiece, String>,
}

impl DownloadEngine {
    pub fn new(
        meta: TorrentMeta,
        tracker_response: &TrackerResponse,
        peer_id: [u8; 20],
        out_dir: &Path,
    ) -> Result<Self> {
        let meta = Arc::new(meta);
        let output = DiskWriter::prepare_output(&meta, out_dir)?;
        let mut sessions = Vec::new();
        let mut last_error = None;
        for addr in tracker_response.peers.iter().copied().take(8) {
            match PeerSession::connect(addr, &meta, peer_id) {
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
            tracker: PieceTracker::new(&meta),
            meta,
            output,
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

    pub fn download_with_progress<F>(&mut self, mut on_progress: F) -> Result<()>
    where
        F: FnMut(String),
    {
        let sessions = std::mem::take(&mut self.sessions);
        if sessions.is_empty() {
            return Err(AppError::DownloadFailed(
                "no reusable peer sessions are available".into(),
            ));
        }

        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();
        let meta = Arc::clone(&self.meta);
        let mut worker_senders = Vec::new();
        let mut worker_live = vec![true; sessions.len()];
        let mut worker_busy = vec![false; sessions.len()];

        thread::scope(|scope| -> Result<()> {
            for (worker_id, session) in sessions.into_iter().enumerate() {
                let (command_tx, command_rx) = mpsc::channel::<WorkerCommand>();
                worker_senders.push(command_tx);
                let result_tx = result_tx.clone();
                let meta = Arc::clone(&meta);
                scope.spawn(move || worker_loop(worker_id, session, meta, command_rx, result_tx));
            }
            drop(result_tx);

            for worker_id in 0..worker_senders.len() {
                dispatch_next_piece(
                    &mut self.tracker,
                    &worker_senders,
                    &mut worker_live,
                    &mut worker_busy,
                    worker_id,
                )?;
            }

            while self.tracker.completed_count() < self.tracker.total_count() {
                if !worker_live.iter().any(|live| *live) {
                    return Err(AppError::DownloadFailed(
                        "all peer sessions failed before the download completed".into(),
                    ));
                }

                let worker_result = result_rx.recv().map_err(|_| {
                    AppError::DownloadFailed(
                        "all peer workers exited before the download completed".into(),
                    )
                })?;
                worker_busy[worker_result.worker_id] = false;

                match worker_result.result {
                    Ok(piece) => {
                        let write_summary = self.write_piece(&piece)?;
                        self.tracker.mark_complete(piece.piece_index)?;
                        on_progress(self.render_progress(&piece, &write_summary));
                    }
                    Err(err) => {
                        if self.tracker.can_retry(worker_result.piece_index)? {
                            self.tracker.reset_missing(worker_result.piece_index)?;
                        } else {
                            let attempts = self.tracker.attempts(worker_result.piece_index)?;
                            return Err(AppError::DownloadFailed(format!(
                                "piece {} failed after {} attempts: {}",
                                worker_result.piece_index, attempts, err
                            )));
                        }
                        worker_live[worker_result.worker_id] = false;
                    }
                }

                for worker_id in 0..worker_senders.len() {
                    if worker_live[worker_id] && !worker_busy[worker_id] {
                        dispatch_next_piece(
                            &mut self.tracker,
                            &worker_senders,
                            &mut worker_live,
                            &mut worker_busy,
                            worker_id,
                        )?;
                    }
                }
            }

            for (worker_id, sender) in worker_senders.iter().enumerate() {
                if worker_live[worker_id] {
                    let _ = sender.send(WorkerCommand::Shutdown);
                }
            }

            Ok(())
        })?;

        Ok(())
    }

    fn render_progress(&self, piece: &VerifiedPiece, write_summary: &WriteSummary) -> String {
        let mut summary = String::new();
        let _ = writeln!(
            &mut summary,
            "piece_progress: {}/{}",
            self.tracker.completed_count(),
            self.tracker.total_count()
        );
        let _ = writeln!(&mut summary, "{}", piece.render_summary());
        let _ = writeln!(&mut summary);
        let _ = writeln!(&mut summary, "{}", write_summary.render_summary());
        summary.trim_end().to_owned()
    }

    fn write_piece(&self, piece: &VerifiedPiece) -> Result<WriteSummary> {
        DiskWriter::write_verified_piece(&self.output, &self.meta, piece.piece_index, &piece.data)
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

fn worker_loop(
    worker_id: usize,
    mut session: PeerSession,
    meta: Arc<TorrentMeta>,
    command_rx: mpsc::Receiver<WorkerCommand>,
    result_tx: mpsc::Sender<WorkerResult>,
) {
    while let Ok(command) = command_rx.recv() {
        match command {
            WorkerCommand::Download(piece_index) => {
                let result = session
                    .download_piece(&meta, piece_index)
                    .map_err(|err| err.to_string());
                let is_err = result.is_err();
                let _ = result_tx.send(WorkerResult {
                    worker_id,
                    piece_index,
                    result,
                });
                if is_err {
                    break;
                }
            }
            WorkerCommand::Shutdown => break,
        }
    }
}

fn dispatch_next_piece(
    tracker: &mut PieceTracker,
    worker_senders: &[mpsc::Sender<WorkerCommand>],
    worker_live: &mut [bool],
    worker_busy: &mut [bool],
    worker_id: usize,
) -> Result<()> {
    if !worker_live[worker_id] || worker_busy[worker_id] {
        return Ok(());
    }

    if let Some(piece_index) = tracker.next_missing_piece() {
        tracker.mark_in_progress(piece_index)?;
        if worker_senders[worker_id]
            .send(WorkerCommand::Download(piece_index))
            .is_err()
        {
            worker_live[worker_id] = false;
            tracker.reset_missing(piece_index)?;
        } else {
            worker_busy[worker_id] = true;
        }
    }

    Ok(())
}
