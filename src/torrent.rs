use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha1::{Digest, Sha1};

use crate::error::{AppError, Result};

#[derive(Debug)]
pub struct TorrentMeta {
    pub announce: String,
    pub info_hash: [u8; 20],
    pub piece_length: u32,
    pub piece_hashes: Vec<[u8; 20]>,
    pub total_length: u64,
    pub name: String,
    pub file_layout: FileLayout,
}

#[derive(Debug)]
pub enum FileLayout {
    SingleFile { length: u64 },
    MultiFile { files: Vec<TorrentFile> },
}

#[derive(Debug)]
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
        let mut parser = ParserState::new(bytes);
        let root = parser.parse_root_dict()?;
        parser.ensure_complete()?;

        let announce = root.get_required_bytes(b"announce")?;
        let announce = decode_utf8(announce, "announce")?;

        let info = root.get_required_dict(b"info")?;
        let info_bytes = root
            .info_raw
            .ok_or_else(|| AppError::InvalidTorrent("missing raw info dictionary".into()))?;
        let info_hash = Sha1::digest(info_bytes).into();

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

#[derive(Debug)]
enum Bencode<'a> {
    Integer(i64),
    Bytes(&'a [u8]),
    List(Vec<Bencode<'a>>),
    Dict(BencodeDict<'a>),
}

#[derive(Debug)]
struct BencodeDict<'a> {
    entries: Vec<(&'a [u8], Bencode<'a>)>,
    info_raw: Option<&'a [u8]>,
}

impl<'a> Bencode<'a> {
    fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn as_dict(&self) -> Option<&BencodeDict<'a>> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }

    fn as_list(&self) -> Option<&[Bencode<'a>]> {
        match self {
            Self::List(items) => Some(items),
            _ => None,
        }
    }
}

impl<'a> BencodeDict<'a> {
    fn get(&self, key: &[u8]) -> Option<&Bencode<'a>> {
        self.entries
            .iter()
            .find_map(|(entry_key, value)| (*entry_key == key).then_some(value))
    }

    fn get_int(&self, key: &[u8]) -> Option<i64> {
        match self.get(key) {
            Some(Bencode::Integer(value)) => Some(*value),
            _ => None,
        }
    }

    fn get_required_bytes(&self, key: &[u8]) -> Result<&'a [u8]> {
        self.get(key).and_then(Bencode::as_bytes).ok_or_else(|| {
            AppError::InvalidTorrent(format!("missing bytes field {}", display_key(key)))
        })
    }

    fn get_required_int(&self, key: &[u8]) -> Result<i64> {
        self.get_int(key).ok_or_else(|| {
            AppError::InvalidTorrent(format!("missing integer field {}", display_key(key)))
        })
    }

    fn get_required_list(&self, key: &[u8]) -> Result<&[Bencode<'a>]> {
        self.get(key).and_then(Bencode::as_list).ok_or_else(|| {
            AppError::InvalidTorrent(format!("missing list field {}", display_key(key)))
        })
    }

    fn get_required_dict(&self, key: &[u8]) -> Result<&BencodeDict<'a>> {
        self.get(key).and_then(Bencode::as_dict).ok_or_else(|| {
            AppError::InvalidTorrent(format!("missing dict field {}", display_key(key)))
        })
    }
}

fn display_key(key: &[u8]) -> String {
    String::from_utf8_lossy(key).into_owned()
}

struct ParserState<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> ParserState<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    fn ensure_complete(&self) -> Result<()> {
        if self.pos == self.input.len() {
            Ok(())
        } else {
            Err(AppError::InvalidTorrent(
                "trailing bytes after root value".into(),
            ))
        }
    }

    fn parse_root_dict(&mut self) -> Result<BencodeDict<'a>> {
        match self.parse_dict(true)? {
            Bencode::Dict(dict) => Ok(dict),
            _ => Err(AppError::InvalidTorrent(
                "torrent root must be a dictionary".into(),
            )),
        }
    }

    fn parse_value(&mut self) -> Result<Bencode<'a>> {
        let next = self.peek_byte()?;
        match next {
            b'i' => self.parse_integer(),
            b'l' => self.parse_list(),
            b'd' => self.parse_dict(false),
            b'0'..=b'9' => self.parse_bytes(),
            _ => Err(AppError::InvalidTorrent(format!(
                "unexpected byte {} at offset {}",
                next, self.pos
            ))),
        }
    }

    fn parse_integer(&mut self) -> Result<Bencode<'a>> {
        self.expect_byte(b'i')?;
        let start = self.pos;
        while self.peek_byte()? != b'e' {
            self.pos += 1;
        }
        let end = self.pos;
        self.expect_byte(b'e')?;

        let raw = std::str::from_utf8(&self.input[start..end]).map_err(|_| {
            AppError::InvalidTorrent(format!("invalid integer encoding at offset {start}"))
        })?;
        let value = raw.parse::<i64>().map_err(|_| {
            AppError::InvalidTorrent(format!("invalid integer value at offset {start}"))
        })?;
        Ok(Bencode::Integer(value))
    }

    fn parse_bytes(&mut self) -> Result<Bencode<'a>> {
        let start = self.pos;
        while matches!(self.peek_byte()?, b'0'..=b'9') {
            self.pos += 1;
        }
        let len_raw = std::str::from_utf8(&self.input[start..self.pos]).map_err(|_| {
            AppError::InvalidTorrent(format!("invalid string length at offset {start}"))
        })?;
        self.expect_byte(b':')?;
        let len = len_raw.parse::<usize>().map_err(|_| {
            AppError::InvalidTorrent(format!("invalid string length at offset {start}"))
        })?;

        let end = self.pos.checked_add(len).ok_or_else(|| {
            AppError::InvalidTorrent("string length overflow while parsing torrent".into())
        })?;
        if end > self.input.len() {
            return Err(AppError::InvalidTorrent(
                "unexpected end of input while reading bytes".into(),
            ));
        }

        let bytes = &self.input[self.pos..end];
        self.pos = end;
        Ok(Bencode::Bytes(bytes))
    }

    fn parse_list(&mut self) -> Result<Bencode<'a>> {
        self.expect_byte(b'l')?;
        let mut items = Vec::new();
        while self.peek_byte()? != b'e' {
            items.push(self.parse_value()?);
        }
        self.expect_byte(b'e')?;
        Ok(Bencode::List(items))
    }

    fn parse_dict(&mut self, capture_info_raw: bool) -> Result<Bencode<'a>> {
        self.expect_byte(b'd')?;
        let mut entries = Vec::new();
        let mut info_raw = None;

        while self.peek_byte()? != b'e' {
            let key = match self.parse_bytes()? {
                Bencode::Bytes(bytes) => bytes,
                _ => unreachable!(),
            };
            let value_start = self.pos;
            let value = self.parse_value()?;
            if capture_info_raw && key == b"info" {
                info_raw = Some(&self.input[value_start..self.pos]);
            }
            entries.push((key, value));
        }

        self.expect_byte(b'e')?;
        Ok(Bencode::Dict(BencodeDict { entries, info_raw }))
    }

    fn peek_byte(&self) -> Result<u8> {
        self.input
            .get(self.pos)
            .copied()
            .ok_or_else(|| AppError::InvalidTorrent("unexpected end of input".into()))
    }

    fn expect_byte(&mut self, expected: u8) -> Result<()> {
        let found = self.peek_byte()?;
        if found == expected {
            self.pos += 1;
            Ok(())
        } else {
            Err(AppError::InvalidTorrent(format!(
                "expected byte {expected} at offset {}, found {found}",
                self.pos
            )))
        }
    }
}
