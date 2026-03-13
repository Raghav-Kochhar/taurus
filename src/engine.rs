use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::diagnostics::Diagnostics;
use crate::disk::{DiskWriter, OutputLayout, WriteSummary};
use crate::error::{AppError, Result};
use crate::peer::{PeerAvailabilitySnapshot, PeerDownloadError, PeerSession, VerifiedPiece};
use crate::pieces::PieceTracker;
use crate::torrent::TorrentMeta;
use crate::tracker::{TrackerAnnounce, TrackerClient, TrackerResponse};
use crate::webseed::WebSeedClient;
use sha1::{Digest, Sha1};

const INBOUND_POLL_INTERVAL: Duration = Duration::from_millis(100);
const INBOUND_WAIT_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct EngineSummary {
    pub total_pieces: usize,
    pub completed_pieces: usize,
    pub output_path: String,
}

pub struct DownloadEngine {
    meta: Arc<TorrentMeta>,
    announce: TrackerAnnounce,
    diagnostics: Diagnostics,
    output: OutputLayout,
    tracker: PieceTracker,
    sessions: Vec<PeerSession>,
    web_seeds: Vec<WebSeedClient>,
    connected_addrs: HashSet<std::net::SocketAddr>,
    tracker_refresh_used: bool,
    inbound_listener: Option<InboundPeerListener>,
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

struct InboundPeerListener {
    receiver: mpsc::Receiver<TcpStream>,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

struct WorkerRegistry<'a> {
    senders: &'a mut Vec<mpsc::Sender<WorkerCommand>>,
    live: &'a mut Vec<bool>,
    busy: &'a mut Vec<bool>,
    availability: &'a mut Vec<PeerAvailabilitySnapshot>,
    piece_blacklist: &'a mut HashMap<usize, HashSet<u32>>,
}

impl DownloadEngine {
    pub fn new(
        meta: TorrentMeta,
        tracker_response: &TrackerResponse,
        announce: TrackerAnnounce,
        out_dir: &Path,
    ) -> Result<Self> {
        Self::new_with_diagnostics(
            meta,
            tracker_response,
            announce,
            out_dir,
            Diagnostics::disabled(),
        )
    }

    pub fn new_with_diagnostics(
        meta: TorrentMeta,
        tracker_response: &TrackerResponse,
        announce: TrackerAnnounce,
        out_dir: &Path,
        diagnostics: Diagnostics,
    ) -> Result<Self> {
        Self::new_with_reserved_listener(
            meta,
            tracker_response,
            announce,
            out_dir,
            None,
            diagnostics,
        )
    }

    pub fn new_with_reserved_listener(
        meta: TorrentMeta,
        tracker_response: &TrackerResponse,
        announce: TrackerAnnounce,
        out_dir: &Path,
        reserved_listener: Option<TcpListener>,
        diagnostics: Diagnostics,
    ) -> Result<Self> {
        let meta = Arc::new(meta);
        let output = DiskWriter::prepare_output(&meta, out_dir)?;
        let tracker = initialize_tracker_from_disk(&meta, &output, diagnostics)?;
        let web_seeds = meta
            .web_seeds
            .iter()
            .filter_map(|url| match WebSeedClient::new(url) {
                Ok(client) => Some(client),
                Err(err) => {
                    diagnostics.emit("webseed_unsupported", err.to_string());
                    None
                }
            })
            .collect::<Vec<_>>();
        let (sessions, connected_addrs) = connect_peer_sessions(
            &meta,
            tracker_response,
            announce.peer_id,
            !web_seeds.is_empty(),
            diagnostics,
        )?;
        let inbound_listener = match reserved_listener {
            Some(listener) => InboundPeerListener::from_listener(listener, diagnostics),
            None => InboundPeerListener::bind(announce.port, diagnostics),
        };

        if sessions.is_empty() && web_seeds.is_empty() && inbound_listener.is_none() {
            return Err(AppError::DownloadFailed(
                "failed to establish any reusable peer session, usable web seed, or inbound listener"
                    .into(),
            ));
        }

        Ok(Self {
            tracker,
            meta,
            announce,
            diagnostics,
            output,
            sessions,
            web_seeds,
            connected_addrs,
            tracker_refresh_used: false,
            inbound_listener,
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
        if sessions.is_empty() && self.web_seeds.is_empty() && self.inbound_listener.is_none() {
            return Err(AppError::DownloadFailed(
                "no reusable peer sessions, web seeds, or inbound listener are available".into(),
            ));
        }

        let (result_tx, result_rx) = mpsc::channel::<WorkerResult>();
        let mut last_progress = Instant::now();
        let started_at = Instant::now();
        let startup_deadline = started_at + INBOUND_WAIT_GRACE;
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
                WorkerRegistry {
                    senders: &mut worker_senders,
                    live: &mut worker_live,
                    busy: &mut worker_busy,
                    availability: &mut worker_availability,
                    piece_blacklist: &mut worker_piece_blacklist,
                },
                self.diagnostics,
            );
        }

        loop {
            self.accept_inbound_peers(
                &result_tx,
                &mut worker_senders,
                &mut worker_live,
                &mut worker_busy,
                &mut worker_availability,
                &mut worker_piece_blacklist,
            );
            dispatch_assignments(
                &mut self.tracker,
                &worker_senders,
                &worker_live,
                &mut worker_busy,
                &worker_availability,
                &worker_piece_blacklist,
                self.diagnostics,
            )?;

            self.try_webseed_progress(&mut on_progress, &worker_busy, &worker_live)?;

            if self.tracker.completed_count() == self.tracker.total_count() {
                self.diagnostics.emit(
                    "startup_summary",
                    format!(
                        "time_to_first_success_s={:.3} completed_pieces={}",
                        started_at.elapsed().as_secs_f64(),
                        self.tracker.completed_count()
                    ),
                );
                break;
            }

            if !worker_live.iter().any(|live| *live)
                && self.web_seeds.is_empty()
                && self.inbound_listener.is_none()
            {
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
                if self.try_webseed_progress(&mut on_progress, &worker_busy, &worker_live)? {
                    continue;
                }
                if worker_senders.is_empty()
                    && self.inbound_listener.is_some()
                    && Instant::now() < startup_deadline
                {
                    thread::sleep(INBOUND_POLL_INTERVAL);
                    continue;
                }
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
                    "no connected peer or supported web seed can make progress on the remaining pieces"
                        .into(),
                ));
            }

            let worker_result = match result_rx.recv_timeout(INBOUND_POLL_INTERVAL) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.diagnostics.is_enabled()
                        && last_progress.elapsed() >= Duration::from_secs(10)
                    {
                        self.diagnostics.emit(
                            "no_progress",
                            format!(
                                "elapsed_without_verified_piece_s={:.1} live_workers={} busy_workers={} completed_pieces={}",
                                last_progress.elapsed().as_secs_f64(),
                                worker_live.iter().filter(|live| **live).count(),
                                worker_busy.iter().filter(|busy| **busy).count(),
                                self.tracker.completed_count()
                            ),
                        );
                        last_progress = Instant::now();
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(AppError::DownloadFailed(
                        "all peer workers exited before the download completed".into(),
                    ));
                }
            };
            worker_busy[worker_result.worker_id] = false;
            let availability_addr = worker_result.availability.addr().to_string();
            worker_availability[worker_result.worker_id] = worker_result.availability;

            match worker_result.outcome {
                WorkerOutcome::VerifiedPiece(piece) => {
                    let write_summary = self.write_piece(&piece)?;
                    self.tracker.mark_complete(piece.piece_index)?;
                    last_progress = Instant::now();
                    on_progress(self.render_progress(&piece, &write_summary));
                }
                WorkerOutcome::PieceUnavailable => {
                    self.diagnostics.emit(
                        "scheduler_unavailable",
                        format!(
                            "worker={} addr={} piece={} action=blacklist_piece_for_worker",
                            worker_result.worker_id, availability_addr, worker_result.piece_index
                        ),
                    );
                    worker_piece_blacklist
                        .entry(worker_result.worker_id)
                        .or_default()
                        .insert(worker_result.piece_index);
                    self.tracker
                        .reset_missing_without_penalty(worker_result.piece_index)?;
                }
                WorkerOutcome::RetryablePieceError(err) => {
                    self.diagnostics.emit(
                        "scheduler_retry",
                        format!(
                            "worker={} addr={} piece={} error={}",
                            worker_result.worker_id,
                            availability_addr,
                            worker_result.piece_index,
                            err
                        ),
                    );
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
                    self.diagnostics.emit(
                        "worker_retired",
                        format!(
                            "worker={} addr={} piece={} error={}",
                            worker_result.worker_id,
                            availability_addr,
                            worker_result.piece_index,
                            err
                        ),
                    );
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

        self.diagnostics.emit(
            "tracker_refresh",
            format!(
                "remaining_pieces={}",
                self.tracker.total_count() - self.tracker.completed_count()
            ),
        );
        let tracker_response = TrackerClient::new().announce_startup_with_diagnostics(
            &self.meta,
            &self.announce,
            self.diagnostics,
        )?;
        let mut added_any = false;
        for addr in tracker_response.peers {
            if self.connected_addrs.contains(&addr) {
                continue;
            }
            match PeerSession::connect(addr, &self.meta, self.announce.peer_id) {
                Ok(session) => {
                    self.diagnostics
                        .emit("peer_connect_success", format!("addr={addr} phase=refresh"));
                    self.connected_addrs.insert(addr);
                    spawn_worker(
                        session,
                        Arc::clone(&self.meta),
                        result_tx.clone(),
                        WorkerRegistry {
                            senders: worker_senders,
                            live: worker_live,
                            busy: worker_busy,
                            availability: worker_availability,
                            piece_blacklist: worker_piece_blacklist,
                        },
                        self.diagnostics,
                    );
                    added_any = true;
                }
                Err(err) => {
                    self.diagnostics.emit(
                        "peer_connect_failure",
                        format!("addr={addr} phase=refresh error={err}"),
                    );
                }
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

    fn try_webseed_progress<F>(
        &mut self,
        on_progress: &mut F,
        worker_busy: &[bool],
        worker_live: &[bool],
    ) -> Result<bool>
    where
        F: FnMut(String),
    {
        if self.web_seeds.is_empty() {
            return Ok(false);
        }

        if worker_busy
            .iter()
            .enumerate()
            .any(|(index, busy)| *busy && worker_live.get(index).copied().unwrap_or(false))
        {
            return Ok(false);
        }

        let Some(piece_index) = self.tracker.next_missing_piece_for(|_| true) else {
            return Ok(false);
        };

        self.tracker.mark_in_progress(piece_index)?;
        for web_seed in &self.web_seeds {
            self.diagnostics.emit(
                "webseed_attempt",
                format!("url={} piece={}", web_seed.source_url(), piece_index),
            );
            match web_seed.fetch_piece(&self.meta, piece_index, self.diagnostics) {
                Ok(piece) => {
                    self.diagnostics.emit(
                        "webseed_success",
                        format!("url={} piece={}", web_seed.source_url(), piece_index),
                    );
                    let write_summary = self.write_piece(&piece)?;
                    self.tracker.mark_complete(piece.piece_index)?;
                    on_progress(self.render_progress(&piece, &write_summary));
                    return Ok(true);
                }
                Err(err) => {
                    self.diagnostics.emit(
                        "webseed_failure",
                        format!(
                            "url={} piece={} error={}",
                            web_seed.source_url(),
                            piece_index,
                            err
                        ),
                    );
                }
            }
        }

        if self.tracker.can_retry(piece_index)? {
            self.tracker.reset_missing(piece_index)?;
            Ok(false)
        } else {
            let attempts = self.tracker.attempts(piece_index)?;
            Err(AppError::DownloadFailed(format!(
                "piece {} failed after {} attempts across peers and web seeds",
                piece_index, attempts
            )))
        }
    }
}

fn initialize_tracker_from_disk(
    meta: &TorrentMeta,
    output: &OutputLayout,
    diagnostics: Diagnostics,
) -> Result<PieceTracker> {
    let mut tracker = PieceTracker::new(meta);

    for piece_index in 0..meta.piece_count() {
        let piece_index = u32::try_from(piece_index)
            .map_err(|_| AppError::DownloadFailed("piece index overflowed u32".into()))?;
        let piece = DiskWriter::read_piece(output, meta, piece_index)?;
        let actual_hash: [u8; 20] = Sha1::digest(&piece).into();
        let expected_hash = meta.piece_hash(piece_index)?;
        if actual_hash == expected_hash {
            tracker.mark_complete(piece_index)?;
            diagnostics.emit(
                "resume_piece_verified",
                format!("piece={piece_index} source=disk"),
            );
        } else if piece.iter().any(|byte| *byte != 0) {
            diagnostics.emit(
                "resume_piece_invalid",
                format!(
                    "piece={} expected={} actual={}",
                    piece_index,
                    hex::encode(expected_hash),
                    hex::encode(actual_hash)
                ),
            );
        }
    }

    if tracker.completed_count() > 0 {
        diagnostics.emit(
            "resume_scan_summary",
            format!(
                "verified_pieces={} total_pieces={}",
                tracker.completed_count(),
                tracker.total_count()
            ),
        );
    }

    Ok(tracker)
}

impl Drop for DownloadEngine {
    fn drop(&mut self) {
        if let Some(listener) = self.inbound_listener.take() {
            listener.stop.store(true, Ordering::Relaxed);
            let _ = listener.handle.join();
        }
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
    allow_fast_webseed_fallback: bool,
    diagnostics: Diagnostics,
) -> Result<(Vec<PeerSession>, HashSet<std::net::SocketAddr>)> {
    let target_connected_sessions = if allow_fast_webseed_fallback { 2 } else { 6 };
    let bootstrap_attempt_limit = if allow_fast_webseed_fallback { 4 } else { 16 };
    let mut sessions = Vec::new();
    let mut connected_addrs = HashSet::new();
    let mut last_error = None;
    for addr in tracker_response
        .peers
        .iter()
        .copied()
        .take(bootstrap_attempt_limit)
    {
        match PeerSession::connect(addr, meta, peer_id) {
            Ok(session) => {
                diagnostics.emit(
                    "peer_connect_success",
                    format!("addr={addr} phase=bootstrap"),
                );
                connected_addrs.insert(addr);
                sessions.push(session);
                if sessions.len() >= target_connected_sessions {
                    break;
                }
            }
            Err(err) => {
                diagnostics.emit(
                    "peer_connect_failure",
                    format!("addr={addr} phase=bootstrap error={err}"),
                );
                last_error = Some(err);
            }
        }
    }

    if sessions.is_empty() {
        let detail = last_error
            .map(|err| err.to_string())
            .unwrap_or_else(|| "tracker returned no connectable peers".into());
        diagnostics.emit("peer_bootstrap_unavailable", detail.clone());
    }

    Ok((sessions, connected_addrs))
}

fn spawn_worker(
    session: PeerSession,
    meta: Arc<TorrentMeta>,
    result_tx: mpsc::Sender<WorkerResult>,
    registry: WorkerRegistry<'_>,
    diagnostics: Diagnostics,
) {
    let worker_id = registry.senders.len();
    let initial_availability = session.availability_snapshot();
    let (command_tx, command_rx) = mpsc::channel::<WorkerCommand>();
    registry.senders.push(command_tx);
    registry.live.push(true);
    registry.busy.push(false);
    registry.availability.push(initial_availability);
    registry.piece_blacklist.entry(worker_id).or_default();

    thread::spawn(move || {
        worker_loop(worker_id, session, meta, command_rx, result_tx, diagnostics)
    });
}

fn worker_loop(
    worker_id: usize,
    mut session: PeerSession,
    meta: Arc<TorrentMeta>,
    command_rx: mpsc::Receiver<WorkerCommand>,
    result_tx: mpsc::Sender<WorkerResult>,
    diagnostics: Diagnostics,
) {
    while let Ok(command) = command_rx.recv() {
        match command {
            WorkerCommand::Download(piece_index) => {
                diagnostics.emit(
                    "piece_assignment",
                    format!(
                        "worker={} addr={} piece={}",
                        worker_id,
                        session.availability_snapshot().addr(),
                        piece_index
                    ),
                );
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
    diagnostics: Diagnostics,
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
            diagnostics.emit(
                "worker_send_failure",
                format!("worker={} piece={}", worker_id, piece_index),
            );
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

impl DownloadEngine {
    fn accept_inbound_peers(
        &mut self,
        result_tx: &mpsc::Sender<WorkerResult>,
        worker_senders: &mut Vec<mpsc::Sender<WorkerCommand>>,
        worker_live: &mut Vec<bool>,
        worker_busy: &mut Vec<bool>,
        worker_availability: &mut Vec<PeerAvailabilitySnapshot>,
        worker_piece_blacklist: &mut HashMap<usize, HashSet<u32>>,
    ) {
        let Some(listener) = &self.inbound_listener else {
            return;
        };

        while let Ok(stream) = listener.receiver.try_recv() {
            let addr = match stream.peer_addr() {
                Ok(addr) => addr,
                Err(err) => {
                    self.diagnostics.emit(
                        "inbound_peer_rejected",
                        format!("addr=<unknown> error={err}"),
                    );
                    continue;
                }
            };

            if self.connected_addrs.contains(&addr) {
                self.diagnostics.emit(
                    "inbound_peer_rejected",
                    format!("addr={addr} error=duplicate"),
                );
                continue;
            }

            match PeerSession::accept(stream, &self.meta, self.announce.peer_id) {
                Ok(session) => {
                    self.diagnostics
                        .emit("inbound_peer_accepted", format!("addr={addr}"));
                    self.connected_addrs.insert(addr);
                    spawn_worker(
                        session,
                        Arc::clone(&self.meta),
                        result_tx.clone(),
                        WorkerRegistry {
                            senders: worker_senders,
                            live: worker_live,
                            busy: worker_busy,
                            availability: worker_availability,
                            piece_blacklist: worker_piece_blacklist,
                        },
                        self.diagnostics,
                    );
                }
                Err(err) => {
                    self.diagnostics
                        .emit("inbound_peer_rejected", format!("addr={addr} error={err}"));
                }
            }
        }
    }
}

impl InboundPeerListener {
    fn bind(port: u16, diagnostics: Diagnostics) -> Option<Self> {
        let listener = match TcpListener::bind(("0.0.0.0", port)) {
            Ok(listener) => listener,
            Err(err) => {
                diagnostics.emit(
                    "inbound_listener_failure",
                    format!("port={port} error={err}"),
                );
                return None;
            }
        };
        Self::from_listener(listener, diagnostics)
    }

    fn from_listener(listener: TcpListener, diagnostics: Diagnostics) -> Option<Self> {
        if let Err(err) = listener.set_nonblocking(true) {
            diagnostics.emit("inbound_listener_failure", format!("error={err}"));
            return None;
        }

        let bound_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(err) => {
                diagnostics.emit("inbound_listener_failure", format!("error={err}"));
                return None;
            }
        };
        diagnostics.emit("inbound_listener_bound", format!("addr={bound_addr}"));

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if tx.send(stream).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(INBOUND_POLL_INTERVAL);
                    }
                    Err(err) => {
                        diagnostics.emit("inbound_listener_error", err.to_string());
                        thread::sleep(INBOUND_POLL_INTERVAL);
                    }
                }
            }
        });

        Some(Self {
            receiver: rx,
            stop,
            handle,
        })
    }
}
