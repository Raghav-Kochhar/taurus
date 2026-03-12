use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceStatus {
    Missing,
    InProgress,
    Complete,
}

#[derive(Debug)]
pub struct PieceTracker {
    statuses: Vec<PieceStatus>,
    attempts: Vec<u32>,
    max_attempts: u32,
}

impl PieceTracker {
    pub fn new(meta: &TorrentMeta) -> Self {
        Self {
            statuses: vec![PieceStatus::Missing; meta.piece_count()],
            attempts: vec![0; meta.piece_count()],
            max_attempts: 3,
        }
    }

    pub fn next_missing_piece(&self) -> Option<u32> {
        self.statuses
            .iter()
            .position(|status| *status == PieceStatus::Missing)
            .and_then(|index| u32::try_from(index).ok())
    }

    pub fn mark_in_progress(&mut self, piece_index: u32) -> Result<()> {
        let index = self.index(piece_index)?;
        let status = self.status_mut(piece_index)?;
        if *status == PieceStatus::Complete {
            return Err(AppError::DownloadFailed(format!(
                "piece {piece_index} is already complete"
            )));
        }
        *status = PieceStatus::InProgress;
        self.attempts[index] += 1;
        Ok(())
    }

    pub fn mark_complete(&mut self, piece_index: u32) -> Result<()> {
        *self.status_mut(piece_index)? = PieceStatus::Complete;
        Ok(())
    }

    pub fn reset_missing(&mut self, piece_index: u32) -> Result<()> {
        *self.status_mut(piece_index)? = PieceStatus::Missing;
        Ok(())
    }

    pub fn attempts(&self, piece_index: u32) -> Result<u32> {
        let index = self.index(piece_index)?;
        Ok(self.attempts[index])
    }

    pub fn can_retry(&self, piece_index: u32) -> Result<bool> {
        Ok(self.attempts(piece_index)? < self.max_attempts)
    }

    pub fn completed_count(&self) -> usize {
        self.statuses
            .iter()
            .filter(|status| **status == PieceStatus::Complete)
            .count()
    }

    pub fn total_count(&self) -> usize {
        self.statuses.len()
    }

    fn status_mut(&mut self, piece_index: u32) -> Result<&mut PieceStatus> {
        let index = self.index(piece_index)?;
        self.statuses.get_mut(index).ok_or_else(|| {
            AppError::DownloadFailed(format!("piece index {piece_index} is out of range"))
        })
    }

    fn index(&self, piece_index: u32) -> Result<usize> {
        let index = usize::try_from(piece_index)
            .map_err(|_| AppError::DownloadFailed("piece index overflowed usize".into()))?;
        self.statuses.get(index).ok_or_else(|| {
            AppError::DownloadFailed(format!("piece index {piece_index} is out of range"))
        })?;
        Ok(index)
    }
}
