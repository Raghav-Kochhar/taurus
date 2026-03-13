use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{AppError, Result};
use crate::torrent::{FileLayout, TorrentMeta};

#[derive(Debug)]
pub struct WriteSummary {
    pub output_root: PathBuf,
    pub bytes_written: usize,
    pub piece_index: u32,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct OutputSpan {
    pub path: PathBuf,
    pub start_offset: u64,
    pub end_offset: u64,
}

#[derive(Debug, Clone)]
pub struct OutputLayout {
    root: PathBuf,
    spans: Vec<OutputSpan>,
}

pub struct DiskWriter;

impl DiskWriter {
    pub fn prepare_output(meta: &TorrentMeta, out_dir: &Path) -> Result<OutputLayout> {
        let root = match &meta.file_layout {
            FileLayout::SingleFile { .. } => out_dir.join(&meta.name),
            FileLayout::MultiFile { .. } => out_dir.join(&meta.name),
        };

        let spans = build_output_spans(meta, &root)?;
        for span in &spans {
            if let Some(parent) = span.path.parent() {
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
                .open(&span.path)
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
            let file_len = span
                .end_offset
                .checked_sub(span.start_offset)
                .ok_or_else(|| AppError::InvalidTorrent("output span underflow".into()))?;
            file.set_len(file_len)
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
        }

        Ok(OutputLayout { root, spans })
    }

    pub fn write_verified_piece(
        output: &OutputLayout,
        meta: &TorrentMeta,
        piece_index: u32,
        data: &[u8],
    ) -> Result<WriteSummary> {
        let piece_size = meta.piece_size(piece_index)?;
        if data.len() != piece_size as usize {
            return Err(AppError::DownloadFailed(format!(
                "verified piece {} length mismatch: expected {}, got {}",
                piece_index,
                piece_size,
                data.len()
            )));
        }

        let offset = u64::from(piece_index)
            .checked_mul(u64::from(meta.piece_length))
            .ok_or_else(|| {
                AppError::InvalidTorrent("piece offset calculation overflowed".into())
            })?;
        let end_offset = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| AppError::InvalidTorrent("piece end offset overflowed".into()))?;

        let mut consumed = 0usize;
        for span in &output.spans {
            if span.end_offset <= offset || span.start_offset >= end_offset {
                continue;
            }

            if let Some(parent) = span.path.parent() {
                fs::create_dir_all(parent).map_err(|source| AppError::PrepareOutputPath {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }

            let write_start = offset.max(span.start_offset);
            let write_end = end_offset.min(span.end_offset);
            let write_len = usize::try_from(write_end - write_start)
                .map_err(|_| AppError::InvalidTorrent("write length does not fit usize".into()))?;
            let file_offset = write_start - span.start_offset;
            let data_offset = usize::try_from(write_start - offset)
                .map_err(|_| AppError::InvalidTorrent("data offset does not fit usize".into()))?;

            let mut file = OpenOptions::new()
                .create(true)
                .write(true)
                .read(true)
                .truncate(false)
                .open(&span.path)
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
            file.seek(SeekFrom::Start(file_offset)).map_err(|source| {
                AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                }
            })?;
            file.write_all(&data[data_offset..data_offset + write_len])
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
            file.flush().map_err(|source| AppError::WriteOutputFile {
                path: span.path.clone(),
                source,
            })?;
            consumed += write_len;
        }

        if consumed != data.len() {
            return Err(AppError::DownloadFailed(format!(
                "piece {} write covered {} of {} bytes",
                piece_index,
                consumed,
                data.len()
            )));
        }

        Ok(WriteSummary {
            output_root: output.root.clone(),
            bytes_written: data.len(),
            piece_index,
            offset,
        })
    }

    pub fn read_piece(
        output: &OutputLayout,
        meta: &TorrentMeta,
        piece_index: u32,
    ) -> Result<Vec<u8>> {
        let piece_size = meta.piece_size(piece_index)?;
        let offset = meta.piece_offset(piece_index)?;
        let end_offset = offset
            .checked_add(u64::from(piece_size))
            .ok_or_else(|| AppError::InvalidTorrent("piece end offset overflowed".into()))?;
        let mut data = vec![0_u8; piece_size as usize];
        let mut consumed = 0usize;

        for span in &output.spans {
            if span.end_offset <= offset || span.start_offset >= end_offset {
                continue;
            }

            let read_start = offset.max(span.start_offset);
            let read_end = end_offset.min(span.end_offset);
            let read_len = usize::try_from(read_end - read_start)
                .map_err(|_| AppError::InvalidTorrent("read length does not fit usize".into()))?;
            let file_offset = read_start - span.start_offset;
            let data_offset = usize::try_from(read_start - offset)
                .map_err(|_| AppError::InvalidTorrent("data offset does not fit usize".into()))?;

            let mut file = OpenOptions::new()
                .read(true)
                .open(&span.path)
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
            file.seek(SeekFrom::Start(file_offset)).map_err(|source| {
                AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                }
            })?;
            file.read_exact(&mut data[data_offset..data_offset + read_len])
                .map_err(|source| AppError::WriteOutputFile {
                    path: span.path.clone(),
                    source,
                })?;
            consumed += read_len;
        }

        if consumed != data.len() {
            return Err(AppError::DownloadFailed(format!(
                "piece {} read covered {} of {} bytes",
                piece_index,
                consumed,
                data.len()
            )));
        }

        Ok(data)
    }
}

impl OutputLayout {
    pub fn root_path(&self) -> &Path {
        &self.root
    }
}

impl WriteSummary {
    pub fn render_summary(&self) -> String {
        format!(
            "write_output: success\noutput_root: {}\npiece_index: {}\nwrite_offset: {}\nbytes_written: {}",
            self.output_root.display(),
            self.piece_index,
            self.offset,
            self.bytes_written
        )
    }
}

fn build_output_spans(meta: &TorrentMeta, root: &Path) -> Result<Vec<OutputSpan>> {
    let mut spans = Vec::new();
    let mut offset = 0u64;

    match &meta.file_layout {
        FileLayout::SingleFile { length } => {
            spans.push(OutputSpan {
                path: root.to_path_buf(),
                start_offset: 0,
                end_offset: *length,
            });
        }
        FileLayout::MultiFile { files } => {
            for file in files {
                let end_offset = offset
                    .checked_add(file.length)
                    .ok_or_else(|| AppError::InvalidTorrent("file span overflowed".into()))?;
                spans.push(OutputSpan {
                    path: root.join(&file.path),
                    start_offset: offset,
                    end_offset,
                });
                offset = end_offset;
            }
        }
    }

    Ok(spans)
}
