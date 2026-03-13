use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;

use crate::disk::{DiskWriter, OutputLayout, WriteSummary};
use crate::error::{AppError, Result};
use crate::peer::{PeerAvailabilitySnapshot, PeerDownloadError, PeerSession, VerifiedPiece};
use crate::pieces::PieceTracker;
use crate::torrent::TorrentMeta;
use crate::tracker::{TrackerAnnounce, TrackerClient, TrackerResponse};

#[derive(Debug)]
pub struct EngineSummary {
    pub total_pieces: usize,
    pub completed_pieces: usize,
    pub output_path: String,
}

pub struct DownloadEngine {
    meta: Arc<TorrentMeta>,
    announce: TrackerAnnounce,
    output: OutputLayout,
    tracker: PieceTracker,
    sessions: Vec<PeerSession>,
    connected_addrs: HashSet<std::net::SocketAddr>,
    tracker_refresh_used: bool,
}

enum WorkerCommand {
    Download(u32),
    Shutdown,
}

enum WorkerOutcome {
    VerifiedPiece(VerifiedPiece),
    PieceUnavailable,
    RetryablePieceError(String),
    FatalSessionError(String),
}

struct WorkerResult {
    worker_id: usize,
    piece_index: u32,
    availability: PeerAvailabilitySnapshot,
    outcome: WorkerOutcome,
}

impl DownloadEngine {
    pub fn new(
        meta: TorrentMeta,
        tracker_response: &TrackerResponse,
        announce: TrackerAnnounce,
        out_dir: &Path,
    ) -> Result<Self> {
        let meta = Arc::new(meta);
        let output = DiskWriter::prepare_output(&meta, out_dir)?;
        let (sessions, connected_addrs) =
            connect_peer_sessions(&meta, tracker_response, announce.peer_id)?;

        if sessions.is_empty() {
            return Err(AppError::DownloadFailed(
                "failed to establish any reusable peer session".into(),
            ));
        }

        Ok(Self {
            tracker: PieceTracker::new(&meta),
            meta,
            announce,
            output,
            sessions,
            connected_addrs,
            tracker_refresh_used: false,
        })
    }

    pub fn summary(&self) -> EngineSummary {
        EngineSummary {
            total_pieces: self.tracker.total_count(),
            completed_pieces: self.tracker.completed_count(),
            output_path: self.output.root_path().display().to_string(),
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
        let mut worker_senders = Vec::new();
        let mut worker_live = Vec::new();
        let mut worker_busy = Vec::new();
        let mut worker_availability = Vec::new();
        let mut worker_piece_blacklist: HashMap<usize, HashSet<u32>> = HashMap::new();

        for session in sessions {
            spawn_worker(
                session,
                Arc::clone(&self.meta),
                result_tx.clone(),
                &mut worker_senders,
                &mut worker_live,
                &mut worker_busy,
                &mut worker_availability,
                &mut worker_piece_blacklist,
            );
        }

        loop {
            dispatch_assignments(
                &mut self.tracker,
                &worker_senders,
                &worker_live,
                &mut worker_busy,
                &worker_availability,
                &worker_piece_blacklist,
            )?;

            if self.tracker.completed_count() == self.tracker.total_count() {
                break;
            }

            if !worker_live.iter().any(|live| *live) {
                return Err(AppError::DownloadFailed(
                    "all peer sessions failed before the download completed".into(),
                ));
            }

            if !has_pending_or_inflight_work(
                &self.tracker,
                &worker_live,
                &worker_busy,
                &worker_availability,
                &worker_piece_blacklist,
            ) {
                if self.try_refresh_workers(
                    &result_tx,
                    &mut worker_senders,
                    &mut worker_live,
                    &mut worker_busy,
                    &mut worker_availability,
                    &mut worker_piece_blacklist,
                )? {
                    continue;
                }
                return Err(AppError::DownloadFailed(
                    "no connected peer currently advertises the remaining pieces".into(),
                ));
            }

            let worker_result = result_rx.recv().map_err(|_| {
                AppError::DownloadFailed(
                    "all peer workers exited before the download completed".into(),
                )
            })?;
            worker_busy[worker_result.worker_id] = false;
            worker_availability[worker_result.worker_id] = worker_result.availability;

            match worker_result.outcome {
                WorkerOutcome::VerifiedPiece(piece) => {
                    let write_summary = self.write_piece(&piece)?;
                    self.tracker.mark_complete(piece.piece_index)?;
                    on_progress(self.render_progress(&piece, &write_summary));
                }
                WorkerOutcome::PieceUnavailable => {
                    worker_piece_blacklist
                        .entry(worker_result.worker_id)
                        .or_default()
                        .insert(worker_result.piece_index);
                    self.tracker
                        .reset_missing_without_penalty(worker_result.piece_index)?;
                }
                WorkerOutcome::RetryablePieceError(err) => {
                    worker_piece_blacklist
                        .entry(worker_result.worker_id)
                        .or_default()
                        .insert(worker_result.piece_index);
                    if self.tracker.can_retry(worker_result.piece_index)? {
                        self.tracker.reset_missing(worker_result.piece_index)?;
                    } else {
                        let attempts = self.tracker.attempts(worker_result.piece_index)?;
                        return Err(AppError::DownloadFailed(format!(
                            "piece {} failed after {} attempts: {}",
                            worker_result.piece_index, attempts, err
                        )));
                    }
                }
                WorkerOutcome::FatalSessionError(err) => {
                    worker_live[worker_result.worker_id] = false;
                    if self.tracker.can_retry(worker_result.piece_index)? {
                        self.tracker.reset_missing(worker_result.piece_index)?;
                    } else {
                        let attempts = self.tracker.attempts(worker_result.piece_index)?;
                        return Err(AppError::DownloadFailed(format!(
                            "piece {} failed after {} attempts: {}",
                            worker_result.piece_index, attempts, err
                        )));
                    }
                }
            }
        }

        for (worker_id, sender) in worker_senders.iter().enumerate() {
            if worker_live.get(worker_id).copied().unwrap_or(false) {
                let _ = sender.send(WorkerCommand::Shutdown);
            }
        }

        Ok(())
    }

    fn try_refresh_workers(
        &mut self,
        result_tx: &mpsc::Sender<WorkerResult>,
        worker_senders: &mut Vec<mpsc::Sender<WorkerCommand>>,
        worker_live: &mut Vec<bool>,
        worker_busy: &mut Vec<bool>,
        worker_availability: &mut Vec<PeerAvailabilitySnapshot>,
        worker_piece_blacklist: &mut HashMap<usize, HashSet<u32>>,
    ) -> Result<bool> {
        if self.tracker_refresh_used {
            return Ok(false);
        }
        self.tracker_refresh_used = true;

        let tracker_response = TrackerClient::new().announce_all(&self.meta, &self.announce)?;
        let mut added_any = false;
        for addr in tracker_response.peers {
            if self.connected_addrs.contains(&addr) {
                continue;
            }
            match PeerSession::connect(addr, &self.meta, self.announce.peer_id) {
                Ok(session) => {
                    self.connected_addrs.insert(addr);
                    spawn_worker(
                        session,
                        Arc::clone(&self.meta),
                        result_tx.clone(),
                        worker_senders,
                        worker_live,
                        worker_busy,
                        worker_availability,
                        worker_piece_blacklist,
                    );
                    added_any = true;
                }
                Err(_) => {}
            }
        }

        Ok(added_any)
    }

    fn render_progress(&self, piece: &VerifiedPiece, write_summary: &WriteSummary) -> String {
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

    fn write_piece(&self, piece: &VerifiedPiece) -> Result<WriteSummary> {
        DiskWriter::write_verified_piece(&self.output, &self.meta, piece.piece_index, &piece.data)
    }
}

impl EngineSummary {
    pub fn render_summary(&self) -> String {
        format!(
            "download_complete: {}/{} pieces written\noutput_root: {}",
            self.completed_pieces, self.total_pieces, self.output_path
        )
    }
}

fn connect_peer_sessions(
    meta: &TorrentMeta,
    tracker_response: &TrackerResponse,
    peer_id: [u8; 20],
) -> Result<(Vec<PeerSession>, HashSet<std::net::SocketAddr>)> {
    let mut sessions = Vec::new();
    let mut connected_addrs = HashSet::new();
    let mut last_error = None;
    for addr in tracker_response.peers.iter().copied().take(16) {
        match PeerSession::connect(addr, meta, peer_id) {
            Ok(session) => {
                connected_addrs.insert(addr);
                sessions.push(session);
            }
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

    Ok((sessions, connected_addrs))
}

fn spawn_worker(
    session: PeerSession,
    meta: Arc<TorrentMeta>,
    result_tx: mpsc::Sender<WorkerResult>,
    worker_senders: &mut Vec<mpsc::Sender<WorkerCommand>>,
    worker_live: &mut Vec<bool>,
    worker_busy: &mut Vec<bool>,
    worker_availability: &mut Vec<PeerAvailabilitySnapshot>,
    worker_piece_blacklist: &mut HashMap<usize, HashSet<u32>>,
) {
    let worker_id = worker_senders.len();
    let initial_availability = session.availability_snapshot();
    let (command_tx, command_rx) = mpsc::channel::<WorkerCommand>();
    worker_senders.push(command_tx);
    worker_live.push(true);
    worker_busy.push(false);
    worker_availability.push(initial_availability);
    worker_piece_blacklist.entry(worker_id).or_default();

    thread::spawn(move || worker_loop(worker_id, session, meta, command_rx, result_tx));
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
                let outcome = match session.download_piece(&meta, piece_index) {
                    Ok(piece) => WorkerOutcome::VerifiedPiece(piece),
                    Err(PeerDownloadError::PieceUnavailable { detail, .. }) => {
                        let _ = detail;
                        WorkerOutcome::PieceUnavailable
                    }
                    Err(PeerDownloadError::Retryable { detail, .. }) => {
                        WorkerOutcome::RetryablePieceError(detail)
                    }
                    Err(PeerDownloadError::Fatal { detail, .. }) => {
                        WorkerOutcome::FatalSessionError(detail)
                    }
                };
                let availability = session.availability_snapshot();
                let is_fatal = matches!(outcome, WorkerOutcome::FatalSessionError(_));
                let _ = result_tx.send(WorkerResult {
                    worker_id,
                    piece_index,
                    availability,
                    outcome,
                });
                if is_fatal {
                    break;
                }
            }
            WorkerCommand::Shutdown => break,
        }
    }
}

fn dispatch_assignments(
    tracker: &mut PieceTracker,
    worker_senders: &[mpsc::Sender<WorkerCommand>],
    worker_live: &[bool],
    worker_busy: &mut [bool],
    worker_availability: &[PeerAvailabilitySnapshot],
    worker_piece_blacklist: &HashMap<usize, HashSet<u32>>,
) -> Result<()> {
    for worker_id in 0..worker_senders.len() {
        if !worker_live.get(worker_id).copied().unwrap_or(false)
            || worker_busy.get(worker_id).copied().unwrap_or(false)
        {
            continue;
        }

        let Some(piece_index) = tracker.next_missing_piece_for(|piece_index| {
            worker_availability
                .get(worker_id)
                .map(|availability| {
                    availability.has_piece(piece_index)
                        && !worker_piece_blacklist
                            .get(&worker_id)
                            .map(|entries| entries.contains(&piece_index))
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        }) else {
            continue;
        };

        tracker.mark_in_progress(piece_index)?;
        if worker_senders[worker_id]
            .send(WorkerCommand::Download(piece_index))
            .is_err()
        {
            worker_busy[worker_id] = false;
            tracker.reset_missing_without_penalty(piece_index)?;
        } else {
            worker_busy[worker_id] = true;
        }
    }

    Ok(())
}

fn has_pending_or_inflight_work(
    tracker: &PieceTracker,
    worker_live: &[bool],
    worker_busy: &[bool],
    worker_availability: &[PeerAvailabilitySnapshot],
    worker_piece_blacklist: &HashMap<usize, HashSet<u32>>,
) -> bool {
    if worker_busy
        .iter()
        .enumerate()
        .any(|(index, busy)| *busy && worker_live.get(index).copied().unwrap_or(false))
    {
        return true;
    }

    tracker
        .next_missing_piece_for(|piece_index| {
            worker_availability
                .iter()
                .enumerate()
                .any(|(worker_id, availability)| {
                    worker_live.get(worker_id).copied().unwrap_or(false)
                        && availability.has_piece(piece_index)
                        && !worker_piece_blacklist
                            .get(&worker_id)
                            .map(|entries| entries.contains(&piece_index))
                            .unwrap_or(false)
                })
        })
        .is_some()
}
