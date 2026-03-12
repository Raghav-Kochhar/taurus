use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use sha1::{Digest, Sha1};
use torrent_cli::wire::{Handshake, Message};

#[derive(Clone)]
pub enum PeerBehavior {
    Good,
    NoPieces,
    NeverUnchoke,
    WrongBlockMetadata,
    CorruptData,
}

pub struct FakeTracker {
    announce_url: String,
    handle: Option<JoinHandle<()>>,
}

pub struct FakePeer {
    pub addr: SocketAddr,
    handle: Option<JoinHandle<()>>,
}

pub struct TestTempDir {
    path: PathBuf,
}

pub fn build_single_file_torrent_bytes(
    announce_url: &str,
    name: &str,
    piece_length: u32,
    data: &[u8],
) -> Vec<u8> {
    let pieces = data
        .chunks(piece_length as usize)
        .flat_map(|chunk| Sha1::digest(chunk).to_vec())
        .collect::<Vec<_>>();
    let info = bencode_dict(vec![
        (b"length".to_vec(), bencode_int(data.len() as i64)),
        (b"name".to_vec(), bencode_bytes(name.as_bytes())),
        (b"piece length".to_vec(), bencode_int(piece_length as i64)),
        (b"pieces".to_vec(), bencode_bytes(&pieces)),
    ]);

    bencode_dict(vec![
        (b"announce".to_vec(), bencode_bytes(announce_url.as_bytes())),
        (b"info".to_vec(), info),
    ])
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
    let path = std::env::temp_dir().join(format!(
        "torrent-cli-tests-{}-{}",
        std::process::id(),
        millis
    ));
    fs::create_dir_all(&path).unwrap();
    TestTempDir { path }
}

impl FakeTracker {
    pub fn success(peers: Vec<SocketAddr>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let announce_url = format!("http://{addr}/announce");
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_http_request(&mut stream);
                let body = tracker_success_body(&peers);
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

    pub fn failure(message: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let announce_url = format!("http://{addr}/announce");
        let message = message.to_owned();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_http_request(&mut stream);
                let body = tracker_failure_body(&message);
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

    pub fn announce_url(&self) -> &str {
        &self.announce_url
    }
}

impl Drop for FakeTracker {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl FakePeer {
    pub fn spawn(piece_data: Vec<Vec<u8>>, total_pieces: usize, behavior: PeerBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = serve_peer(&mut stream, &piece_data, total_pieces, behavior);
            }
        });

        Self {
            addr,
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

fn serve_peer(
    stream: &mut TcpStream,
    piece_data: &[Vec<u8>],
    total_pieces: usize,
    behavior: PeerBehavior,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let handshake = Handshake::read_from(stream)?;
    Handshake::new(handshake.info_hash, [b'P'; 20]).write_to(stream)?;

    let bitfield = match behavior {
        PeerBehavior::NoPieces => vec![0; total_pieces.div_ceil(8)],
        _ => make_bitfield(total_pieces, 0..piece_data.len() as u32),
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
            Message::Interested => {}
            Message::Request {
                index,
                begin,
                length,
            } => {
                let mut block = piece_data[index as usize]
                    [begin as usize..(begin + length) as usize]
                    .to_vec();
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

fn tracker_success_body(peers: &[SocketAddr]) -> Vec<u8> {
    let compact = peers
        .iter()
        .flat_map(|addr| match addr {
            SocketAddr::V4(v4) => {
                let mut bytes = v4.ip().octets().to_vec();
                bytes.extend_from_slice(&v4.port().to_be_bytes());
                bytes
            }
            SocketAddr::V6(_) => panic!("tests only support IPv4 peers"),
        })
        .collect::<Vec<_>>();

    bencode_dict(vec![
        (b"interval".to_vec(), bencode_int(60)),
        (b"peers".to_vec(), bencode_bytes(&compact)),
    ])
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
