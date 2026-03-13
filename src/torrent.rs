use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use crate::bencode::parse_root_dict;
use sha1::{Digest, Sha1};

use crate::error::{AppError, Result};

#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub announce: String,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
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
        let trackers = parse_trackers(&root, &announce)?;
        let web_seeds = parse_web_seeds(&root)?;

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
                    validate_path_segment(
                        &segment,
                        &format!("info.files[{index}].path[{part_index}]"),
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
            trackers,
            web_seeds,
            info_hash,
            piece_length,
            piece_hashes,
            total_length,
            name,
            file_layout,
        })
    }

    pub fn from_info_bytes(
        info_bytes: &[u8],
        trackers: &[String],
        web_seeds: &[String],
    ) -> Result<Self> {
        let root = build_torrent_root_bytes(info_bytes, trackers, web_seeds);
        Self::from_bytes(&root)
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
        let _ = writeln!(&mut summary, "primary_tracker: {}", self.announce);
        let _ = writeln!(&mut summary, "tracker_count: {}", self.trackers.len());
        let _ = writeln!(&mut summary, "web_seed_count: {}", self.web_seeds.len());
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
        let _ = writeln!(
            &mut summary,
            "output_root: {}",
            out_dir.join(&self.name).display()
        );
        if let FileLayout::MultiFile { files } = &self.file_layout
            && let Some(first_file) = files.first()
        {
            let _ = writeln!(&mut summary, "first_file: {}", first_file.path.display());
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

    pub fn piece_offset(&self, piece_index: u32) -> Result<u64> {
        let piece_index = usize::try_from(piece_index)
            .map_err(|_| AppError::InvalidTorrent("piece index does not fit usize".into()))?;
        if piece_index >= self.piece_hashes.len() {
            return Err(AppError::InvalidTorrent(format!(
                "piece index {piece_index} is out of range"
            )));
        }

        u64::try_from(piece_index)
            .map_err(|_| AppError::InvalidTorrent("piece index does not fit u64".into()))?
            .checked_mul(u64::from(self.piece_length))
            .ok_or_else(|| AppError::InvalidTorrent("piece offset calculation overflowed".into()))
    }
}

fn build_torrent_root_bytes(
    info_bytes: &[u8],
    trackers: &[String],
    web_seeds: &[String],
) -> Vec<u8> {
    let mut entries = Vec::new();
    let primary = trackers.first().map(String::as_bytes).unwrap_or_default();
    entries.push((b"announce".to_vec(), bencode_bytes(primary)));
    if trackers.len() > 1 {
        let tiers = trackers
            .iter()
            .map(|tracker| bencode_list(vec![bencode_bytes(tracker.as_bytes())]))
            .collect::<Vec<_>>();
        entries.push((b"announce-list".to_vec(), bencode_list(tiers)));
    }
    if !web_seeds.is_empty() {
        let urls = web_seeds
            .iter()
            .map(|seed| bencode_bytes(seed.as_bytes()))
            .collect::<Vec<_>>();
        entries.push((b"url-list".to_vec(), bencode_list(urls)));
    }
    entries.push((b"info".to_vec(), info_bytes.to_vec()));
    bencode_dict(entries)
}

fn parse_trackers(
    root: &crate::bencode::BencodeDict<'_>,
    primary_announce: &str,
) -> Result<Vec<String>> {
    let mut trackers = Vec::new();
    let mut seen = HashSet::new();
    push_unique_tracker(&mut trackers, &mut seen, primary_announce);

    if let Some(raw_announce_list) = root.get(b"announce-list") {
        let tiers = raw_announce_list.as_list().ok_or_else(|| {
            AppError::InvalidTorrent("announce-list must be a list of tracker tiers".into())
        })?;
        for (tier_index, tier) in tiers.iter().enumerate() {
            let urls = tier.as_list().ok_or_else(|| {
                AppError::InvalidTorrent(format!(
                    "announce-list[{tier_index}] must be a list of tracker URLs"
                ))
            })?;
            for (url_index, url) in urls.iter().enumerate() {
                let tracker = decode_utf8(
                    url.as_bytes().ok_or_else(|| {
                        AppError::InvalidTorrent(format!(
                            "announce-list[{tier_index}][{url_index}] must be bytes"
                        ))
                    })?,
                    "announce-list",
                )?;
                push_unique_tracker(&mut trackers, &mut seen, &tracker);
            }
        }
    }

    Ok(trackers)
}

fn parse_web_seeds(root: &crate::bencode::BencodeDict<'_>) -> Result<Vec<String>> {
    let mut web_seeds = Vec::new();
    let mut seen = HashSet::new();

    if let Some(raw_url_list) = root.get(b"url-list") {
        match raw_url_list {
            value if value.as_bytes().is_some() => {
                let url = decode_utf8(value.as_bytes().expect("checked above"), "url-list")?;
                push_unique_web_seed(&mut web_seeds, &mut seen, &url);
            }
            value if value.as_list().is_some() => {
                for (index, entry) in value.as_list().expect("checked above").iter().enumerate() {
                    let url = decode_utf8(
                        entry.as_bytes().ok_or_else(|| {
                            AppError::InvalidTorrent(format!(
                                "url-list[{index}] must be a byte string"
                            ))
                        })?,
                        "url-list",
                    )?;
                    push_unique_web_seed(&mut web_seeds, &mut seen, &url);
                }
            }
            _ => {
                return Err(AppError::InvalidTorrent(
                    "url-list must be a string or list of strings".into(),
                ));
            }
        }
    }

    Ok(web_seeds)
}

fn push_unique_tracker(trackers: &mut Vec<String>, seen: &mut HashSet<String>, tracker: &str) {
    let tracker = tracker.trim();
    if tracker.is_empty() {
        return;
    }
    if seen.insert(tracker.to_owned()) {
        trackers.push(tracker.to_owned());
    }
}

fn push_unique_web_seed(web_seeds: &mut Vec<String>, seen: &mut HashSet<String>, web_seed: &str) {
    let web_seed = web_seed.trim();
    if web_seed.is_empty() {
        return;
    }
    if seen.insert(web_seed.to_owned()) {
        web_seeds.push(web_seed.to_owned());
    }
}

fn validate_path_segment(segment: &str, field: &str) -> Result<()> {
    let path = Path::new(segment);
    let mut components = path.components();
    let first = components
        .next()
        .ok_or_else(|| AppError::InvalidTorrent(format!("{field} must not be empty")))?;
    if components.next().is_some() {
        return Err(AppError::InvalidTorrent(format!(
            "{field} must be a single relative path segment"
        )));
    }

    match first {
        Component::Normal(_) => Ok(()),
        _ => Err(AppError::InvalidTorrent(format!(
            "{field} must be a single relative path segment"
        ))),
    }
}

fn parse_piece_hashes(raw: &[u8]) -> Result<Vec<[u8; 20]>> {
    if !raw.len().is_multiple_of(20) {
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

fn bencode_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut encoded = format!("{}:", bytes.len()).into_bytes();
    encoded.extend_from_slice(bytes);
    encoded
}

fn bencode_list(values: Vec<Vec<u8>>) -> Vec<u8> {
    let mut encoded = vec![b'l'];
    for value in values {
        encoded.extend_from_slice(&value);
    }
    encoded.push(b'e');
    encoded
}

fn bencode_dict(mut entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    entries.sort_by(|(left, _), (right, _)| left.cmp(right));
    let mut encoded = vec![b'd'];
    for (key, value) in entries {
        encoded.extend_from_slice(&bencode_bytes(&key));
        encoded.extend_from_slice(&value);
    }
    encoded.push(b'e');
    encoded
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use sha1::{Digest, Sha1};

    use super::{FileLayout, TorrentMeta};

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

    fn valid_multi_file_torrent() -> Vec<u8> {
        let piece = Sha1::digest(b"abcd");
        let files = bencode_list(vec![
            bencode_dict(vec![
                (b"length".to_vec(), bencode_int(4)),
                (
                    b"path".to_vec(),
                    bencode_list(vec![bencode_bytes(b"dir"), bencode_bytes(b"a.bin")]),
                ),
            ]),
            bencode_dict(vec![
                (b"length".to_vec(), bencode_int(4)),
                (
                    b"path".to_vec(),
                    bencode_list(vec![bencode_bytes(b"dir"), bencode_bytes(b"b.bin")]),
                ),
            ]),
        ]);
        let info = bencode_dict(vec![
            (b"files".to_vec(), files),
            (b"name".to_vec(), bencode_bytes(b"bundle")),
            (b"piece length".to_vec(), bencode_int(4)),
            (b"pieces".to_vec(), bencode_bytes(&piece)),
        ]);
        bencode_dict(vec![
            (b"announce".to_vec(), bencode_bytes(b"http://tracker.test")),
            (
                b"url-list".to_vec(),
                bencode_list(vec![bencode_bytes(b"http://cdn.test/bundle/")]),
            ),
            (
                b"announce-list".to_vec(),
                bencode_list(vec![
                    bencode_list(vec![bencode_bytes(b"http://tracker.test")]),
                    bencode_list(vec![bencode_bytes(b"udp://tracker:80")]),
                ]),
            ),
            (b"info".to_vec(), info),
        ])
    }

    fn bencode_int(value: i64) -> Vec<u8> {
        format!("i{value}e").into_bytes()
    }

    fn bencode_bytes(bytes: &[u8]) -> Vec<u8> {
        let mut encoded = format!("{}:", bytes.len()).into_bytes();
        encoded.extend_from_slice(bytes);
        encoded
    }

    fn bencode_list(items: Vec<Vec<u8>>) -> Vec<u8> {
        let mut encoded = vec![b'l'];
        for item in items {
            encoded.extend_from_slice(&item);
        }
        encoded.push(b'e');
        encoded
    }

    fn bencode_dict(mut entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        let mut encoded = vec![b'd'];
        for (key, value) in entries {
            encoded.extend_from_slice(&bencode_bytes(&key));
            encoded.extend_from_slice(&value);
        }
        encoded.push(b'e');
        encoded
    }

    #[test]
    fn parses_single_file_torrent_and_matches_expected_hash() {
        let meta = TorrentMeta::from_bytes(&valid_torrent()).unwrap();

        assert_eq!(meta.announce, "http://tracker.test");
        assert_eq!(meta.trackers, vec!["http://tracker.test".to_string()]);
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

    #[test]
    fn parses_announce_list_and_multi_file_layout() {
        let meta = TorrentMeta::from_bytes(&valid_multi_file_torrent()).unwrap();

        assert_eq!(
            meta.trackers,
            vec![
                "http://tracker.test".to_string(),
                "udp://tracker:80".to_string()
            ]
        );
        assert_eq!(meta.web_seeds, vec!["http://cdn.test/bundle/".to_string()]);

        match meta.file_layout {
            FileLayout::MultiFile { files } => {
                assert_eq!(files.len(), 2);
                assert_eq!(files[0].path, PathBuf::from("dir").join("a.bin"));
                assert_eq!(files[1].path, PathBuf::from("dir").join("b.bin"));
            }
            FileLayout::SingleFile { .. } => panic!("expected multi-file layout"),
        }
    }

    #[test]
    fn rejects_invalid_multi_file_path_segments() {
        let invalid_torrents = [
            b"d8:announce19:http://tracker.test4:infod5:filesld6:lengthi4e4:pathl2:..eee4:name6:bundle12:piece lengthi4e6:pieces20:\x81\xfe\x8b\xfe\x87Wl>\xcb\"Bo\x8eW\x84s\x82\x91z\xcfee".to_vec(),
            b"d8:announce19:http://tracker.test4:infod5:filesld6:lengthi4e4:pathl11:nested/patheee4:name6:bundle12:piece lengthi4e6:pieces20:\x81\xfe\x8b\xfe\x87Wl>\xcb\"Bo\x8eW\x84s\x82\x91z\xcfee".to_vec(),
            b"d8:announce19:http://tracker.test4:infod5:filesld6:lengthi4e4:pathl9:/absoluteeee4:name6:bundle12:piece lengthi4e6:pieces20:\x81\xfe\x8b\xfe\x87Wl>\xcb\"Bo\x8eW\x84s\x82\x91z\xcfee".to_vec(),
        ];

        for torrent in invalid_torrents {
            let err = TorrentMeta::from_bytes(&torrent).unwrap_err().to_string();
            assert!(err.contains("single relative path segment"), "{err}");
        }
    }

    #[test]
    fn parses_single_and_list_web_seeds() {
        let single = bencode_dict(vec![
            (b"announce".to_vec(), bencode_bytes(b"http://tracker.test")),
            (
                b"url-list".to_vec(),
                bencode_bytes(b"http://cdn.test/file.bin"),
            ),
            (
                b"info".to_vec(),
                bencode_dict(vec![
                    (b"length".to_vec(), bencode_int(4)),
                    (b"name".to_vec(), bencode_bytes(b"file.bin")),
                    (b"piece length".to_vec(), bencode_int(4)),
                    (b"pieces".to_vec(), bencode_bytes(&Sha1::digest(b"abcd"))),
                ]),
            ),
        ]);
        let meta = TorrentMeta::from_bytes(&single).unwrap();
        assert_eq!(meta.web_seeds, vec!["http://cdn.test/file.bin".to_string()]);

        let list = bencode_dict(vec![
            (b"announce".to_vec(), bencode_bytes(b"http://tracker.test")),
            (
                b"url-list".to_vec(),
                bencode_list(vec![
                    bencode_bytes(b"http://cdn.test/a"),
                    bencode_bytes(b"http://cdn.test/a"),
                    bencode_bytes(b"http://cdn.test/b"),
                ]),
            ),
            (
                b"info".to_vec(),
                bencode_dict(vec![
                    (b"length".to_vec(), bencode_int(4)),
                    (b"name".to_vec(), bencode_bytes(b"file.bin")),
                    (b"piece length".to_vec(), bencode_int(4)),
                    (b"pieces".to_vec(), bencode_bytes(&Sha1::digest(b"abcd"))),
                ]),
            ),
        ]);
        let meta = TorrentMeta::from_bytes(&list).unwrap();
        assert_eq!(
            meta.web_seeds,
            vec![
                "http://cdn.test/a".to_string(),
                "http://cdn.test/b".to_string()
            ]
        );
    }
}
