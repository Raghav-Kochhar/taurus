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
        self.next_missing_piece_for(|_| true)
    }

    pub fn next_missing_piece_for<F>(&self, mut predicate: F) -> Option<u32>
    where
        F: FnMut(u32) -> bool,
    {
        self.statuses
            .iter()
            .enumerate()
            .find(|(index, status)| {
                *status == &PieceStatus::Missing
                    && u32::try_from(*index).map(&mut predicate).unwrap_or(false)
            })
            .map(|(index, _)| index)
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

    pub fn reset_missing_without_penalty(&mut self, piece_index: u32) -> Result<()> {
        let index = self.index(piece_index)?;
        *self.status_mut(piece_index)? = PieceStatus::Missing;
        if self.attempts[index] > 0 {
            self.attempts[index] -= 1;
        }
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

#[cfg(test)]
mod tests {
    use sha1::{Digest, Sha1};

    use crate::torrent::TorrentMeta;

    use super::{PieceStatus, PieceTracker};

    fn meta() -> TorrentMeta {
        let mut pieces = Vec::new();
        for chunk in [b"abcd".as_slice(), b"efgh".as_slice(), b"ijk".as_slice()] {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut torrent =
            b"d8:announce19:http://tracker.test4:infod6:lengthi11e4:name10:sample.bin12:piece lengthi4e6:pieces60:"
                .to_vec();
        torrent.extend_from_slice(&pieces);
        torrent.push(b'e');
        torrent.push(b'e');
        TorrentMeta::from_bytes(&torrent).unwrap()
    }

    #[test]
    fn tracks_missing_in_progress_and_complete() {
        let meta = meta();
        let mut tracker = PieceTracker::new(&meta);

        assert_eq!(tracker.next_missing_piece(), Some(0));
        tracker.mark_in_progress(0).unwrap();
        assert_eq!(tracker.next_missing_piece(), Some(1));
        tracker.mark_complete(0).unwrap();
        assert_eq!(tracker.completed_count(), 1);
    }

    #[test]
    fn counts_attempts_and_limits_retries() {
        let meta = meta();
        let mut tracker = PieceTracker::new(&meta);

        for expected_attempt in 1..=3 {
            tracker.mark_in_progress(0).unwrap();
            assert_eq!(tracker.attempts(0).unwrap(), expected_attempt);
            if expected_attempt < 3 {
                assert!(tracker.can_retry(0).unwrap());
                tracker.reset_missing(0).unwrap();
            }
        }

        assert!(!tracker.can_retry(0).unwrap());
    }

    #[test]
    fn rejects_invalid_indices() {
        let meta = meta();
        let mut tracker = PieceTracker::new(&meta);

        let err = tracker.mark_complete(99).unwrap_err().to_string();
        assert!(err.contains("out of range"));
    }

    #[test]
    fn enum_is_stable_for_tests() {
        assert_eq!(PieceStatus::Missing, PieceStatus::Missing);
    }
}
