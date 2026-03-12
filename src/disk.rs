use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{AppError, Result};
use crate::torrent::{FileLayout, TorrentMeta};

#[derive(Debug)]
pub struct WriteSummary {
    pub output_file: PathBuf,
    pub bytes_written: usize,
    pub piece_index: u32,
    pub offset: u64,
}

#[derive(Debug)]
pub struct OutputFile {
    pub path: PathBuf,
}

pub struct DiskWriter;

impl DiskWriter {
    pub fn prepare_output(meta: &TorrentMeta, out_dir: &Path) -> Result<OutputFile> {
        let output_file = match &meta.file_layout {
            FileLayout::SingleFile { .. } => out_dir.join(&meta.name),
            FileLayout::MultiFile { .. } => {
                return Err(AppError::UnsupportedLayout(
                    "multi-file torrents are not yet supported for disk writes".into(),
                ));
            }
        };

        if let Some(parent) = output_file.parent() {
            fs::create_dir_all(parent).map_err(|source| AppError::PrepareOutputPath {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(false)
            .open(&output_file)
            .map_err(|source| AppError::WriteOutputFile {
                path: output_file.clone(),
                source,
            })?;
        file.set_len(meta.total_length)
            .map_err(|source| AppError::WriteOutputFile {
                path: output_file.clone(),
                source,
            })?;

        Ok(OutputFile { path: output_file })
    }

    pub fn write_verified_piece(
        output: &OutputFile,
        meta: &TorrentMeta,
        piece_index: u32,
        data: &[u8],
    ) -> Result<WriteSummary> {
        let mut file = OpenOptions::new()
            .write(true)
            .read(true)
            .truncate(false)
            .open(&output.path)
            .map_err(|source| AppError::WriteOutputFile {
                path: output.path.clone(),
                source,
            })?;
        let piece_size = u64::from(meta.piece_length);
        let offset = u64::from(piece_index)
            .checked_mul(piece_size)
            .ok_or_else(|| {
                AppError::InvalidTorrent("piece offset calculation overflowed".into())
            })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|source| AppError::WriteOutputFile {
                path: output.path.clone(),
                source,
            })?;
        file.write_all(data)
            .map_err(|source| AppError::WriteOutputFile {
                path: output.path.clone(),
                source,
            })?;
        file.flush().map_err(|source| AppError::WriteOutputFile {
            path: output.path.clone(),
            source,
        })?;

        Ok(WriteSummary {
            output_file: output.path.clone(),
            bytes_written: data.len(),
            piece_index,
            offset,
        })
    }
}

impl WriteSummary {
    pub fn render_summary(&self) -> String {
        format!(
            "write_output: success\noutput_file: {}\npiece_index: {}\nwrite_offset: {}\nbytes_written: {}",
            self.output_file.display(),
            self.piece_index,
            self.offset,
            self.bytes_written
        )
    }
}
