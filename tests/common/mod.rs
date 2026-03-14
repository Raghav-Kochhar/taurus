use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};
use taurus::wire::{Handshake, Message};

#[derive(Clone)]
pub enum PeerBehavior {
    Good,
    NoPieces,
    NeverUnchoke,
    WrongBlockMetadata,
    CorruptData,
    StallAfterInterested,
}

pub struct FakeTracker {
    announce_url: String,
    handle: Option<JoinHandle<()>>,
}

pub struct FakeUdpTracker {
    announce_url: String,
    handle: Option<JoinHandle<()>>,
}

pub struct FakePeer {
    pub addr: SocketAddr,
    handle: Option<JoinHandle<()>>,
}

pub struct FakeWebSeed {
    base_url: String,
    handle: Option<JoinHandle<()>>,
}

pub struct FakeInboundPeer {
    handle: Option<JoinHandle<()>>,
}

pub struct TestTempDir {
    path: PathBuf,
}

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
const TEST_SERVER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const TEST_SERVER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

pub fn build_single_file_torrent_bytes(
    announce_url: &str,
    name: &str,
    piece_length: u32,
    data: &[u8],
) -> Vec<u8> {
    build_torrent_bytes(
        announce_url,
        &[],
        &[],
        name,
        piece_length,
        vec![(PathBuf::from(name), data.to_vec())],
    )
}

pub fn build_multi_file_torrent_bytes(
    announce_url: &str,
    announce_list: &[&str],
    name: &str,
    piece_length: u32,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> Vec<u8> {
    build_torrent_bytes(announce_url, announce_list, &[], name, piece_length, files)
}

pub fn build_single_file_torrent_with_webseeds(
    announce_url: &str,
    web_seeds: &[&str],
    name: &str,
    piece_length: u32,
    data: &[u8],
) -> Vec<u8> {
    build_torrent_bytes(
        announce_url,
        &[],
        web_seeds,
        name,
        piece_length,
        vec![(PathBuf::from(name), data.to_vec())],
    )
}

pub fn build_multi_file_torrent_with_webseeds(
    announce_url: &str,
    web_seeds: &[&str],
    name: &str,
    piece_length: u32,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> Vec<u8> {
    build_torrent_bytes(announce_url, &[], web_seeds, name, piece_length, files)
}

pub fn piece_slices(data: &[u8], piece_length: u32) -> Vec<Vec<u8>> {
    data.chunks(piece_length as usize)
        .map(|chunk| chunk.to_vec())
        .collect()
}

pub fn temp_dir() -> TestTempDir {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let unique = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "taurus-tests-{}-{}-{}",
        std::process::id(),
        millis,
        unique,
    ));
    fs::create_dir_all(&path).unwrap();
    TestTempDir { path }
}

impl FakeTracker {
    pub fn success(peers: Vec<SocketAddr>) -> Self {
        Self::with_body(tracker_success_body(&peers, &[]))
    }

    pub fn success_with_peers6(peers: Vec<SocketAddr>, peers6: Vec<SocketAddr>) -> Self {
        Self::with_body(tracker_success_body(&peers, &peers6))
    }

    pub fn failure(message: &str) -> Self {
        Self::with_body(tracker_failure_body(message))
    }

    pub fn announce_url(&self) -> &str {
        &self.announce_url
    }

    fn with_body(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let announce_url = format!("http://{addr}/announce");
        let handle = thread::spawn(move || {
            if let Some((mut stream, _)) = accept_with_timeout(&listener, TEST_SERVER_TIMEOUT) {
                let _ = read_http_request(&mut stream);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        Self {
            announce_url,
            handle: Some(handle),
        }
    }
}

impl Drop for FakeTracker {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl FakeUdpTracker {
    pub fn success(peers: Vec<SocketAddr>) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        socket
            .set_read_timeout(Some(TEST_SERVER_POLL_INTERVAL))
            .unwrap();
        let announce_url = format!("udp://{addr}/announce");
        let handle = thread::spawn(move || {
            let mut buffer = [0_u8; 2048];
            if let Some((len, remote)) =
                recv_from_with_timeout(&socket, &mut buffer, TEST_SERVER_TIMEOUT)
                && len >= 16
            {
                let transaction_id =
                    i32::from_be_bytes(buffer[12..16].try_into().expect("length checked"));
                let mut response = Vec::with_capacity(16);
                response.extend_from_slice(&0_i32.to_be_bytes());
                response.extend_from_slice(&transaction_id.to_be_bytes());
                response.extend_from_slice(&0x0102030405060708_i64.to_be_bytes());
                let _ = socket.send_to(&response, remote);
            }

            if let Some((len, remote)) =
                recv_from_with_timeout(&socket, &mut buffer, TEST_SERVER_TIMEOUT)
                && len >= 98
            {
                let transaction_id =
                    i32::from_be_bytes(buffer[12..16].try_into().expect("length checked"));
                let mut response = Vec::new();
                response.extend_from_slice(&1_i32.to_be_bytes());
                response.extend_from_slice(&transaction_id.to_be_bytes());
                response.extend_from_slice(&60_u32.to_be_bytes());
                response.extend_from_slice(&0_u32.to_be_bytes());
                response.extend_from_slice(&(peers.len() as u32).to_be_bytes());
                for peer in peers {
                    match peer {
                        SocketAddr::V4(v4) => {
                            response.extend_from_slice(&v4.ip().octets());
                            response.extend_from_slice(&v4.port().to_be_bytes());
                        }
                        SocketAddr::V6(_) => {
                            panic!("UDP tracker test only supports IPv4 peers")
                        }
                    }
                }
                let _ = socket.send_to(&response, remote);
            }
        });

        Self {
            announce_url,
            handle: Some(handle),
        }
    }

    pub fn announce_url(&self) -> &str {
        &self.announce_url
    }
}

impl Drop for FakeUdpTracker {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl FakePeer {
    pub fn spawn(piece_data: Vec<Vec<u8>>, total_pieces: usize, behavior: PeerBehavior) -> Self {
        Self::spawn_with_available(
            piece_data,
            total_pieces,
            (0..u32::try_from(total_pieces).unwrap()).collect(),
            behavior,
        )
    }

    pub fn spawn_with_available(
        piece_data: Vec<Vec<u8>>,
        total_pieces: usize,
        available_pieces: Vec<u32>,
        behavior: PeerBehavior,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = thread::spawn(move || {
            if let Some((mut stream, _)) = accept_with_timeout(&listener, TEST_SERVER_TIMEOUT) {
                let _ = serve_peer(
                    &mut stream,
                    &piece_data,
                    total_pieces,
                    &available_pieces,
                    behavior,
                );
            }
        });

        Self {
            addr,
            handle: Some(handle),
        }
    }
}

impl FakeWebSeed {
    pub fn single_file(name: &str, data: Vec<u8>) -> Self {
        Self::from_files(format!("/{name}"), vec![(PathBuf::from(name), data)], false)
    }

    pub fn multi_file(root_name: &str, files: Vec<(PathBuf, Vec<u8>)>) -> Self {
        Self::from_files("/".to_string(), prefix_files(root_name, files), true)
    }

    fn from_files(base_path: String, files: Vec<(PathBuf, Vec<u8>)>, directory_base: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = if directory_base {
            format!("http://{addr}{}/", base_path.trim_end_matches('/'))
        } else {
            format!("http://{addr}{base_path}")
        };
        let request_prefix = if directory_base {
            base_path.trim_end_matches('/').to_string()
        } else {
            String::new()
        };
        let file_map = Arc::new(
            files
                .into_iter()
                .map(|(path, data)| {
                    (
                        normalize_request_path_with_prefix(&request_prefix, &path),
                        data,
                    )
                })
                .collect::<HashMap<_, _>>(),
        );
        let handle = thread::spawn(move || {
            let started = std::time::Instant::now();
            while started.elapsed() < std::time::Duration::from_secs(30) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_http_request(&mut stream);
                        let request_text = String::from_utf8_lossy(&request);
                        let request_path = parse_request_path(&request_text);
                        let range = parse_range_header(&request_text);
                        let Some(file_bytes) = file_map.get(&request_path) else {
                            let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(response.as_bytes());
                            continue;
                        };
                        let body = if let Some((start, end)) = range {
                            file_bytes[start..=end].to_vec()
                        } else {
                            file_bytes.clone()
                        };
                        let status = if range.is_some() {
                            "206 Partial Content"
                        } else {
                            "200 OK"
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(TEST_SERVER_POLL_INTERVAL);
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            handle: Some(handle),
        }
    }

    pub fn url(&self) -> &str {
        &self.base_url
    }
}

impl FakeInboundPeer {
    pub fn spawn(
        target_addr: SocketAddr,
        piece_data: Vec<Vec<u8>>,
        total_pieces: usize,
        info_hash: [u8; 20],
    ) -> Self {
        Self::spawn_with_info_hash(target_addr, piece_data, total_pieces, info_hash, info_hash)
    }

    pub fn spawn_with_info_hash(
        target_addr: SocketAddr,
        piece_data: Vec<Vec<u8>>,
        total_pieces: usize,
        actual_info_hash: [u8; 20],
        expected_info_hash: [u8; 20],
    ) -> Self {
        let handle = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(150));
            if let Ok(mut stream) = TcpStream::connect(target_addr) {
                let _ = Handshake::new(actual_info_hash, [b'I'; 20]).write_to(&mut stream);
                if let Ok(handshake) = Handshake::read_from(&mut stream)
                    && handshake.info_hash == expected_info_hash
                {
                    let available = (0..u32::try_from(total_pieces).unwrap()).collect::<Vec<_>>();
                    let _ = serve_peer_after_handshake(
                        &mut stream,
                        &piece_data,
                        total_pieces,
                        &available,
                        PeerBehavior::Good,
                    );
                }
            }
        });

        Self {
            handle: Some(handle),
        }
    }
}

impl Drop for FakePeer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeWebSeed {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeInboundPeer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl TestTempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn build_torrent_bytes(
    announce_url: &str,
    announce_list: &[&str],
    web_seeds: &[&str],
    name: &str,
    piece_length: u32,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> Vec<u8> {
    let data = files
        .iter()
        .flat_map(|(_, contents)| contents.clone())
        .collect::<Vec<_>>();
    let pieces = data
        .chunks(piece_length as usize)
        .flat_map(|chunk| Sha1::digest(chunk).to_vec())
        .collect::<Vec<_>>();

    let info = if files.len() == 1 && files[0].0 == std::path::Path::new(name) {
        bencode_dict(vec![
            (b"length".to_vec(), bencode_int(data.len() as i64)),
            (b"name".to_vec(), bencode_bytes(name.as_bytes())),
            (b"piece length".to_vec(), bencode_int(piece_length as i64)),
            (b"pieces".to_vec(), bencode_bytes(&pieces)),
        ])
    } else {
        let file_entries = files
            .into_iter()
            .map(|(path, contents)| {
                let parts = path
                    .components()
                    .map(|component| {
                        let value = component.as_os_str().to_string_lossy().into_owned();
                        bencode_bytes(value.as_bytes())
                    })
                    .collect::<Vec<_>>();
                bencode_dict(vec![
                    (b"length".to_vec(), bencode_int(contents.len() as i64)),
                    (b"path".to_vec(), bencode_list(parts)),
                ])
            })
            .collect::<Vec<_>>();

        bencode_dict(vec![
            (b"files".to_vec(), bencode_list(file_entries)),
            (b"name".to_vec(), bencode_bytes(name.as_bytes())),
            (b"piece length".to_vec(), bencode_int(piece_length as i64)),
            (b"pieces".to_vec(), bencode_bytes(&pieces)),
        ])
    };

    let mut root_entries = vec![
        (b"announce".to_vec(), bencode_bytes(announce_url.as_bytes())),
        (b"info".to_vec(), info),
    ];
    if !announce_list.is_empty() {
        let tiers = announce_list
            .iter()
            .map(|tracker| bencode_list(vec![bencode_bytes(tracker.as_bytes())]))
            .collect::<Vec<_>>();
        root_entries.push((b"announce-list".to_vec(), bencode_list(tiers)));
    }
    if !web_seeds.is_empty() {
        let urls = web_seeds
            .iter()
            .map(|url| bencode_bytes(url.as_bytes()))
            .collect::<Vec<_>>();
        root_entries.push((b"url-list".to_vec(), bencode_list(urls)));
    }

    bencode_dict(root_entries)
}

fn accept_with_timeout(
    listener: &TcpListener,
    timeout: std::time::Duration,
) -> Option<(TcpStream, SocketAddr)> {
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        match listener.accept() {
            Ok(connection) => return Some(connection),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(TEST_SERVER_POLL_INTERVAL);
            }
            Err(_) => return None,
        }
    }
    None
}

fn recv_from_with_timeout(
    socket: &UdpSocket,
    buffer: &mut [u8],
    timeout: std::time::Duration,
) -> Option<(usize, SocketAddr)> {
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        match socket.recv_from(buffer) {
            Ok(result) => return Some(result),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(TEST_SERVER_POLL_INTERVAL);
            }
            Err(_) => return None,
        }
    }
    None
}

fn serve_peer(
    stream: &mut TcpStream,
    piece_data: &[Vec<u8>],
    total_pieces: usize,
    available_pieces: &[u32],
    behavior: PeerBehavior,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let handshake = Handshake::read_from(stream)?;
    Handshake::new(handshake.info_hash, [b'P'; 20]).write_to(stream)?;
    serve_peer_after_handshake(stream, piece_data, total_pieces, available_pieces, behavior)
}

fn serve_peer_after_handshake(
    stream: &mut TcpStream,
    piece_data: &[Vec<u8>],
    total_pieces: usize,
    available_pieces: &[u32],
    behavior: PeerBehavior,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let bitfield = match behavior {
        PeerBehavior::NoPieces => vec![0; total_pieces.div_ceil(8)],
        _ => make_bitfield(total_pieces, available_pieces.iter().copied()),
    };
    Message::Bitfield(bitfield).write_to(stream)?;
    if !matches!(behavior, PeerBehavior::NeverUnchoke) {
        Message::Unchoke.write_to(stream)?;
    }

    while let Ok(message) = Message::read_from(stream) {
        match message {
            Message::Interested if matches!(behavior, PeerBehavior::NeverUnchoke) => {
                return Ok(());
            }
            Message::Interested if matches!(behavior, PeerBehavior::StallAfterInterested) => {
                thread::sleep(std::time::Duration::from_secs(6));
                return Ok(());
            }
            Message::Interested => {}
            Message::Request {
                index,
                begin,
                length,
            } => {
                if !available_pieces.contains(&index) {
                    continue;
                }
                let mut block =
                    piece_data[index as usize][begin as usize..(begin + length) as usize].to_vec();
                let (response_index, response_begin) = match behavior {
                    PeerBehavior::WrongBlockMetadata => (index + 1, begin + 1),
                    _ => (index, begin),
                };
                if matches!(behavior, PeerBehavior::CorruptData) && !block.is_empty() {
                    block[0] ^= 0xFF;
                }
                Message::Piece {
                    index: response_index,
                    begin: response_begin,
                    block,
                }
                .write_to(stream)?;
            }
            _ => {}
        }
    }

    Ok(())
}

fn read_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    while let Ok(read) = stream.read(&mut buffer) {
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    request
}

fn tracker_success_body(peers: &[SocketAddr], peers6: &[SocketAddr]) -> Vec<u8> {
    let compact = peers
        .iter()
        .flat_map(|addr| match addr {
            SocketAddr::V4(v4) => {
                let mut bytes = v4.ip().octets().to_vec();
                bytes.extend_from_slice(&v4.port().to_be_bytes());
                bytes
            }
            SocketAddr::V6(_) => panic!("tests only support IPv4 peers in peers"),
        })
        .collect::<Vec<_>>();
    let compact6 = peers6
        .iter()
        .flat_map(|addr| match addr {
            SocketAddr::V6(v6) => {
                let mut bytes = v6.ip().octets().to_vec();
                bytes.extend_from_slice(&v6.port().to_be_bytes());
                bytes
            }
            SocketAddr::V4(_) => panic!("tests only support IPv6 peers in peers6"),
        })
        .collect::<Vec<_>>();

    let mut entries = vec![
        (b"interval".to_vec(), bencode_int(60)),
        (b"peers".to_vec(), bencode_bytes(&compact)),
    ];
    if !compact6.is_empty() {
        entries.push((b"peers6".to_vec(), bencode_bytes(&compact6)));
    }
    bencode_dict(entries)
}

fn tracker_failure_body(message: &str) -> Vec<u8> {
    bencode_dict(vec![(
        b"failure reason".to_vec(),
        bencode_bytes(message.as_bytes()),
    )])
}

fn make_bitfield(total_pieces: usize, pieces: impl Iterator<Item = u32>) -> Vec<u8> {
    let mut bitfield = vec![0_u8; total_pieces.div_ceil(8)];
    for piece_index in pieces {
        let byte_index = (piece_index / 8) as usize;
        let bit_index = (piece_index % 8) as u8;
        bitfield[byte_index] |= 1 << (7 - bit_index);
    }
    bitfield
}

fn bencode_int(value: i64) -> Vec<u8> {
    format!("i{value}e").into_bytes()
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
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut encoded = Vec::from([b'd']);
    for (key, value) in entries {
        encoded.extend_from_slice(&bencode_bytes(&key));
        encoded.extend_from_slice(&value);
    }
    encoded.push(b'e');
    encoded
}

pub fn localhost_ipv6(port: u16) -> SocketAddr {
    SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port)
}

fn parse_range_header(request: &str) -> Option<(usize, usize)> {
    let line = request
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("range:"))?;
    let value = line.split(':').nth(1)?.trim();
    let bytes = value.strip_prefix("bytes=")?;
    let (start, end) = bytes.split_once('-')?;
    let start = start.parse::<usize>().ok()?;
    let end = end.parse::<usize>().ok()?;
    Some((start, end))
}

fn parse_request_path(request: &str) -> String {
    request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string()
}

fn normalize_request_path_with_prefix(prefix: &str, path: &Path) -> String {
    let joined = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    if prefix.is_empty() {
        format!("/{}", joined)
    } else {
        format!("{}/{}", prefix.trim_end_matches('/'), joined)
    }
}

fn prefix_files(root_name: &str, files: Vec<(PathBuf, Vec<u8>)>) -> Vec<(PathBuf, Vec<u8>)> {
    files
        .into_iter()
        .map(|(path, data)| (PathBuf::from(root_name).join(path), data))
        .collect()
}
