use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::bencode::parse_root_dict;
use sha1::{Digest, Sha1};

use crate::error::{AppError, Result};

#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub announce: String,
    pub info_hash: [u8; 20],
    pub piece_length: u32,
    pub piece_hashes: Vec<[u8; 20]>,
    pub total_length: u64,
    pub name: String,
    pub file_layout: FileLayout,
}

#[derive(Debug, Clone)]
pub enum FileLayout {
    SingleFile { length: u64 },
    MultiFile { files: Vec<TorrentFile> },
}

#[derive(Debug, Clone)]
pub struct TorrentFile {
    pub length: u64,
    pub path: PathBuf,
}

impl TorrentMeta {
    pub fn from_file(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|source| AppError::ReadTorrentFile {
            path: path.to_path_buf(),
            source,
        })?;

        Self::from_bytes(&bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let root = parse_root_dict(bytes)?;

        let announce = root.get_required_bytes(b"announce")?;
        let announce = decode_utf8(announce, "announce")?;

        let info = root.get_required_dict(b"info")?;
        let info_hash = Sha1::digest(info.raw_value).into();

        let name = decode_utf8(info.get_required_bytes(b"name")?, "info.name")?;
        let piece_length = to_u32(info.get_required_int(b"piece length")?, "info.piece length")?;
        let piece_hashes = parse_piece_hashes(info.get_required_bytes(b"pieces")?)?;

        let file_layout = if let Some(length) = info.get_int(b"length") {
            FileLayout::SingleFile {
                length: to_u64(length, "info.length")?,
            }
        } else {
            let files = info.get_required_list(b"files")?;
            let mut parsed_files = Vec::with_capacity(files.len());

            for (index, entry) in files.iter().enumerate() {
                let file_dict = entry.as_dict().ok_or_else(|| {
                    AppError::InvalidTorrent(format!("info.files[{index}] must be a dictionary"))
                })?;
                let file_length =
                    to_u64(file_dict.get_required_int(b"length")?, "info.files.length")?;
                let path_parts = file_dict.get_required_list(b"path")?;
                let mut file_path = PathBuf::new();
                for (part_index, part) in path_parts.iter().enumerate() {
                    let segment = decode_utf8(
                        part.as_bytes().ok_or_else(|| {
                            AppError::InvalidTorrent(format!(
                                "info.files[{index}].path[{part_index}] must be bytes"
                            ))
                        })?,
                        "info.files.path",
                    )?;
                    file_path.push(segment);
                }

                parsed_files.push(TorrentFile {
                    length: file_length,
                    path: file_path,
                });
            }

            FileLayout::MultiFile {
                files: parsed_files,
            }
        };

        let total_length = match &file_layout {
            FileLayout::SingleFile { length } => *length,
            FileLayout::MultiFile { files } => files.iter().map(|file| file.length).sum(),
        };

        Ok(Self {
            announce,
            info_hash,
            piece_length,
            piece_hashes,
            total_length,
            name,
            file_layout,
        })
    }

    pub fn render_summary(&self, torrent_path: &Path, out_dir: &Path) -> String {
        let mut summary = String::new();
        let file_mode = match &self.file_layout {
            FileLayout::SingleFile { .. } => "single-file",
            FileLayout::MultiFile { .. } => "multi-file",
        };
        let file_count = match &self.file_layout {
            FileLayout::SingleFile { .. } => 1,
            FileLayout::MultiFile { files } => files.len(),
        };

        let _ = writeln!(&mut summary, "torrent: {}", torrent_path.display());
        let _ = writeln!(&mut summary, "output: {}", out_dir.display());
        let _ = writeln!(&mut summary, "name: {}", self.name);
        let _ = writeln!(&mut summary, "announce: {}", self.announce);
        let _ = writeln!(&mut summary, "info_hash: {}", hex::encode(self.info_hash));
        let _ = writeln!(&mut summary, "piece_length: {} bytes", self.piece_length);
        let _ = writeln!(&mut summary, "pieces: {}", self.piece_hashes.len());
        let _ = writeln!(
            &mut summary,
            "total_size: {} bytes ({})",
            self.total_length,
            format_bytes(self.total_length)
        );
        let _ = writeln!(&mut summary, "layout: {file_mode}");
        let _ = writeln!(&mut summary, "files: {file_count}");
        if let FileLayout::MultiFile { files } = &self.file_layout {
            if let Some(first_file) = files.first() {
                let _ = writeln!(&mut summary, "first_file: {}", first_file.path.display());
            }
        }

        summary.trim_end().to_owned()
    }

    pub fn piece_count(&self) -> usize {
        self.piece_hashes.len()
    }

    pub fn piece_size(&self, piece_index: u32) -> Result<u32> {
        let piece_index = usize::try_from(piece_index)
            .map_err(|_| AppError::InvalidTorrent("piece index does not fit usize".into()))?;
        if piece_index >= self.piece_hashes.len() {
            return Err(AppError::InvalidTorrent(format!(
                "piece index {piece_index} is out of range"
            )));
        }

        let last_piece_index = self.piece_hashes.len() - 1;
        if piece_index < last_piece_index {
            return Ok(self.piece_length);
        }

        let full_pieces = u64::try_from(last_piece_index)
            .map_err(|_| AppError::InvalidTorrent("piece count does not fit u64".into()))?;
        let consumed = full_pieces
            .checked_mul(u64::from(self.piece_length))
            .ok_or_else(|| AppError::InvalidTorrent("piece size calculation overflowed".into()))?;
        let remaining = self
            .total_length
            .checked_sub(consumed)
            .ok_or_else(|| AppError::InvalidTorrent("piece size underflow".into()))?;
        u32::try_from(remaining)
            .map_err(|_| AppError::InvalidTorrent("last piece size does not fit into u32".into()))
    }

    pub fn piece_hash(&self, piece_index: u32) -> Result<[u8; 20]> {
        let piece_index = usize::try_from(piece_index)
            .map_err(|_| AppError::InvalidTorrent("piece index does not fit usize".into()))?;
        self.piece_hashes.get(piece_index).copied().ok_or_else(|| {
            AppError::InvalidTorrent(format!("piece index {piece_index} is out of range"))
        })
    }
}

fn parse_piece_hashes(raw: &[u8]) -> Result<Vec<[u8; 20]>> {
    if raw.len() % 20 != 0 {
        return Err(AppError::InvalidTorrent(
            "info.pieces length must be a multiple of 20".into(),
        ));
    }

    Ok(raw
        .chunks_exact(20)
        .map(|chunk| {
            let mut hash = [0_u8; 20];
            hash.copy_from_slice(chunk);
            hash
        })
        .collect())
}

fn decode_utf8(bytes: &[u8], field: &str) -> Result<String> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| AppError::InvalidTorrent(format!("{field} must be valid UTF-8")))
}

fn to_u32(value: i64, field: &str) -> Result<u32> {
    u32::try_from(value)
        .map_err(|_| AppError::InvalidTorrent(format!("{field} must be a non-negative u32")))
}

fn to_u64(value: i64, field: &str) -> Result<u64> {
    u64::try_from(value)
        .map_err(|_| AppError::InvalidTorrent(format!("{field} must be a non-negative u64")))
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use sha1::{Digest, Sha1};

    use super::TorrentMeta;

    const EXPECTED_INFO_HASH: &str = "9d64298c793dfe3f6ada84a99bff0025ed565618";

    fn build_torrent(pieces_blob: &[u8]) -> Vec<u8> {
        let mut bytes = b"d8:announce19:http://tracker.test4:infod6:lengthi11e4:name10:sample.bin12:piece lengthi4e6:pieces"
            .to_vec();
        bytes.extend_from_slice(format!("{}:", pieces_blob.len()).as_bytes());
        bytes.extend_from_slice(pieces_blob);
        bytes.push(b'e');
        bytes.push(b'e');
        bytes
    }

    fn valid_torrent() -> Vec<u8> {
        let data = [b"abcd".as_slice(), b"efgh".as_slice(), b"ijk".as_slice()];
        let pieces = data
            .into_iter()
            .flat_map(|chunk| Sha1::digest(chunk).to_vec())
            .collect::<Vec<_>>();
        build_torrent(&pieces)
    }

    #[test]
    fn parses_single_file_torrent_and_matches_expected_hash() {
        let meta = TorrentMeta::from_bytes(&valid_torrent()).unwrap();

        assert_eq!(meta.announce, "http://tracker.test");
        assert_eq!(meta.name, "sample.bin");
        assert_eq!(meta.piece_length, 4);
        assert_eq!(meta.piece_count(), 3);
        assert_eq!(meta.total_length, 11);
        assert_eq!(hex::encode(meta.info_hash), EXPECTED_INFO_HASH);
    }

    #[test]
    fn computes_piece_sizes_for_regular_and_last_piece() {
        let meta = TorrentMeta::from_bytes(&valid_torrent()).unwrap();

        assert_eq!(meta.piece_size(0).unwrap(), 4);
        assert_eq!(meta.piece_size(1).unwrap(), 4);
        assert_eq!(meta.piece_size(2).unwrap(), 3);
    }

    #[test]
    fn rejects_invalid_piece_hash_blob_length() {
        let invalid = build_torrent(b"abc");
        let err = TorrentMeta::from_bytes(&invalid).unwrap_err().to_string();
        assert!(err.contains("multiple of 20"));
    }

    #[test]
    fn rejects_out_of_range_piece_index() {
        let meta = TorrentMeta::from_bytes(&valid_torrent()).unwrap();
        let err = meta.piece_hash(10).unwrap_err().to_string();
        assert!(err.contains("out of range"));
    }
}
