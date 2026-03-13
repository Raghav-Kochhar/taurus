use std::collections::HashSet;
use std::fmt::Write as _;
use std::io;
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs, UdpSocket,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Url;
use reqwest::blocking::Client;

use crate::bencode::parse_root_dict;
use crate::diagnostics::Diagnostics;
use crate::error::{AppError, Result};
use crate::torrent::TorrentMeta;

const DEFAULT_PORT: u16 = 6881;
const NUM_WANT: u32 = 30;
const UDP_PROTOCOL_ID: i64 = 0x41727101980;
const UDP_ACTION_CONNECT: i32 = 0;
const UDP_ACTION_ANNOUNCE: i32 = 1;
const UDP_TIMEOUT: Duration = Duration::from_secs(3);
const STARTUP_TARGET_PEERS: usize = 60;
const STARTUP_TARGET_TRACKERS: usize = 2;

#[derive(Debug, Clone)]
pub struct TrackerAnnounce {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub compact: bool,
    pub event: Option<&'static str>,
    pub numwant: u32,
}

#[derive(Debug, Clone)]
pub struct TrackerResponse {
    pub interval: Option<u32>,
    pub peers: Vec<SocketAddr>,
    pub successful_trackers: Vec<String>,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum TrackerEndpoint {
    Http(Url),
    Udp { url: String, addr: SocketAddr },
}

pub struct TrackerClient {
    http: Client,
}

impl Default for TrackerClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackerAnnounce {
    pub fn for_torrent(meta: &TorrentMeta) -> Self {
        Self {
            info_hash: meta.info_hash,
            peer_id: build_peer_id(),
            port: DEFAULT_PORT,
            uploaded: 0,
            downloaded: 0,
            left: meta.total_length,
            compact: true,
            event: Some("started"),
            numwant: NUM_WANT,
        }
    }

    pub fn for_info_hash(info_hash: [u8; 20]) -> Self {
        Self {
            info_hash,
            peer_id: build_peer_id(),
            port: DEFAULT_PORT,
            uploaded: 0,
            downloaded: 0,
            left: 0,
            compact: true,
            event: Some("started"),
            numwant: NUM_WANT,
        }
    }
}

impl TrackerResponse {
    pub fn render_summary(&self) -> String {
        let mut summary = String::new();
        let _ = writeln!(&mut summary, "tracker_peers: {}", self.peers.len());
        let _ = writeln!(
            &mut summary,
            "tracker_sources: {}",
            self.successful_trackers.len()
        );
        if !self.failures.is_empty() {
            let _ = writeln!(&mut summary, "tracker_failures: {}", self.failures.len());
        }
        if let Some(interval) = self.interval {
            let _ = writeln!(&mut summary, "tracker_interval: {interval}s");
        }
        if let Some(tracker) = self.successful_trackers.first() {
            let _ = writeln!(&mut summary, "first_successful_tracker: {tracker}");
        }
        if let Some(peer) = self.peers.first() {
            let _ = writeln!(&mut summary, "first_peer: {peer}");
        }

        summary.trim_end().to_owned()
    }
}

impl TrackerClient {
    pub fn new() -> Self {
        let http = Client::builder()
            .user_agent("torrent-cli/0.1")
            .build()
            .expect("tracker HTTP client should build");
        Self { http }
    }

    pub fn announce_all(
        &self,
        meta: &TorrentMeta,
        request: &TrackerAnnounce,
    ) -> Result<TrackerResponse> {
        self.announce_all_with_diagnostics(meta, request, Diagnostics::disabled())
    }

    pub fn announce_startup_with_diagnostics(
        &self,
        meta: &TorrentMeta,
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        self.announce_trackers_with_policy(&meta.trackers, request, diagnostics, true)
    }

    pub fn announce_all_with_diagnostics(
        &self,
        meta: &TorrentMeta,
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        self.announce_trackers_with_policy(&meta.trackers, request, diagnostics, false)
    }

    pub fn announce_startup_trackers_with_diagnostics(
        &self,
        trackers: &[String],
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        self.announce_trackers_with_policy(trackers, request, diagnostics, true)
    }

    pub fn announce_all_trackers_with_diagnostics(
        &self,
        trackers: &[String],
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        self.announce_trackers_with_policy(trackers, request, diagnostics, false)
    }

    fn announce_trackers_with_policy(
        &self,
        trackers: &[String],
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
        startup_mode: bool,
    ) -> Result<TrackerResponse> {
        let endpoints = trackers
            .iter()
            .map(|tracker| parse_tracker_endpoint(tracker))
            .collect::<Vec<_>>();

        let mut peers = Vec::new();
        let mut seen_peers = HashSet::new();
        let mut interval = None;
        let mut successful_trackers = Vec::new();
        let mut failures = Vec::new();

        for endpoint in endpoints {
            match endpoint {
                Ok(endpoint) => {
                    let started = std::time::Instant::now();
                    diagnostics.emit(
                        "tracker_attempt",
                        format!("scheme={} url={}", endpoint.scheme(), endpoint.display()),
                    );
                    match self.announce_endpoint(&endpoint, request, diagnostics) {
                        Ok(response) => {
                            diagnostics.emit(
                                "tracker_success",
                                format!(
                                    "scheme={} url={} peers={} elapsed_ms={:.1}",
                                    endpoint.scheme(),
                                    endpoint.display(),
                                    response.peers.len(),
                                    started.elapsed().as_secs_f64() * 1000.0
                                ),
                            );
                            if interval.is_none() {
                                interval = response.interval;
                            }
                            successful_trackers.push(endpoint.display().to_owned());
                            for peer in response.peers {
                                if seen_peers.insert(peer) {
                                    peers.push(peer);
                                }
                            }
                        }
                        Err(err) => {
                            diagnostics.emit(
                                "tracker_failure",
                                format!(
                                    "scheme={} url={} elapsed_ms={:.1} error={}",
                                    endpoint.scheme(),
                                    endpoint.display(),
                                    started.elapsed().as_secs_f64() * 1000.0,
                                    err
                                ),
                            );
                            failures.push(err.to_string());
                        }
                    }
                    if startup_mode
                        && successful_trackers.len() >= STARTUP_TARGET_TRACKERS
                        && peers.len() >= STARTUP_TARGET_PEERS
                    {
                        diagnostics.emit(
                            "tracker_startup_budget_met",
                            format!(
                                "successful_trackers={} peers={}",
                                successful_trackers.len(),
                                peers.len()
                            ),
                        );
                        break;
                    }
                }
                Err(err) => failures.push(err.to_string()),
            }
        }

        if successful_trackers.is_empty() {
            return Err(AppError::AllTrackersFailed {
                details: failures.join("; "),
            });
        }

        Ok(TrackerResponse {
            interval,
            peers,
            successful_trackers,
            failures,
        })
    }

    fn announce_endpoint(
        &self,
        endpoint: &TrackerEndpoint,
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        match endpoint {
            TrackerEndpoint::Http(url) => self.announce_http(url, request, diagnostics),
            TrackerEndpoint::Udp { url, addr } => {
                self.announce_udp(url, *addr, request, diagnostics)
            }
        }
    }

    fn announce_http(
        &self,
        announce_url: &Url,
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        let url = build_announce_url(announce_url.as_str(), request);
        let response = self
            .http
            .get(&url)
            .send()
            .map_err(|source| AppError::TrackerRequest {
                url: announce_url.as_str().to_owned(),
                source,
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(AppError::TrackerHttpStatus {
                url: announce_url.as_str().to_owned(),
                status,
            });
        }

        let body = response
            .bytes()
            .map_err(|source| AppError::TrackerRequest {
                url: announce_url.as_str().to_owned(),
                source,
            })?;
        parse_tracker_response_with_diagnostics(&body, diagnostics)
    }

    fn announce_udp(
        &self,
        announce_url: &str,
        tracker_addr: SocketAddr,
        request: &TrackerAnnounce,
        diagnostics: Diagnostics,
    ) -> Result<TrackerResponse> {
        let socket = bind_udp_socket(tracker_addr)?;
        socket
            .set_read_timeout(Some(UDP_TIMEOUT))
            .map_err(|err| AppError::UdpTrackerProtocol {
                url: announce_url.to_owned(),
                message: err.to_string(),
            })?;
        socket.set_write_timeout(Some(UDP_TIMEOUT)).map_err(|err| {
            AppError::UdpTrackerProtocol {
                url: announce_url.to_owned(),
                message: err.to_string(),
            }
        })?;

        let connection_id = udp_connect(&socket, tracker_addr, announce_url)
            .or_else(|_| udp_connect(&socket, tracker_addr, announce_url))?;
        let response = udp_announce(&socket, tracker_addr, announce_url, connection_id, request)
            .or_else(|_| {
                udp_announce(&socket, tracker_addr, announce_url, connection_id, request)
            })?;
        diagnostics.emit(
            "tracker_response",
            format!(
                "scheme=udp formats=compact_v4 peers={} interval={}",
                response.peers.len(),
                response.interval.unwrap_or_default()
            ),
        );
        Ok(response)
    }
}

impl TrackerEndpoint {
    pub fn display(&self) -> &str {
        match self {
            Self::Http(url) => url.as_str(),
            Self::Udp { url, .. } => url.as_str(),
        }
    }

    pub fn scheme(&self) -> &'static str {
        match self {
            Self::Http(url) if url.scheme() == "https" => "https",
            Self::Http(_) => "http",
            Self::Udp { .. } => "udp",
        }
    }
}

fn parse_tracker_endpoint(raw: &str) -> Result<TrackerEndpoint> {
    let url = Url::parse(raw).map_err(|_| AppError::UnsupportedTrackerUrl(raw.to_owned()))?;
    match url.scheme() {
        "http" | "https" => Ok(TrackerEndpoint::Http(url)),
        "udp" => {
            let host = url.host_str().ok_or_else(|| AppError::TrackerResolve {
                url: raw.to_owned(),
                message: "missing host".into(),
            })?;
            let port = url.port().ok_or_else(|| AppError::TrackerResolve {
                url: raw.to_owned(),
                message: "missing UDP tracker port".into(),
            })?;
            let addr = resolve_tracker_addr(host, port, raw)?;
            Ok(TrackerEndpoint::Udp {
                url: raw.to_owned(),
                addr,
            })
        }
        _ => Err(AppError::UnsupportedTrackerUrl(raw.to_owned())),
    }
}

fn resolve_tracker_addr(host: &str, port: u16, raw: &str) -> Result<SocketAddr> {
    (host, port)
        .to_socket_addrs()
        .map_err(|err| AppError::TrackerResolve {
            url: raw.to_owned(),
            message: err.to_string(),
        })?
        .next()
        .ok_or_else(|| AppError::TrackerResolve {
            url: raw.to_owned(),
            message: "no socket addresses resolved".into(),
        })
}

fn bind_udp_socket(tracker_addr: SocketAddr) -> Result<UdpSocket> {
    let bind_addr = match tracker_addr {
        SocketAddr::V4(_) => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)),
    };
    UdpSocket::bind(bind_addr).map_err(|err| AppError::UdpTrackerProtocol {
        url: tracker_addr.to_string(),
        message: err.to_string(),
    })
}

fn udp_connect(socket: &UdpSocket, tracker_addr: SocketAddr, announce_url: &str) -> Result<i64> {
    let transaction_id = build_transaction_id();
    let mut request = [0_u8; 16];
    request[..8].copy_from_slice(&UDP_PROTOCOL_ID.to_be_bytes());
    request[8..12].copy_from_slice(&UDP_ACTION_CONNECT.to_be_bytes());
    request[12..16].copy_from_slice(&transaction_id.to_be_bytes());
    socket
        .send_to(&request, tracker_addr)
        .map_err(|err| udp_io_error(announce_url, err))?;

    let mut response = [0_u8; 16];
    let (len, _) = socket
        .recv_from(&mut response)
        .map_err(|err| udp_io_error(announce_url, err))?;
    if len < 16 {
        return Err(AppError::UdpTrackerProtocol {
            url: announce_url.to_owned(),
            message: "short UDP connect response".into(),
        });
    }

    let action = i32::from_be_bytes(response[0..4].try_into().expect("length checked"));
    let response_tx = i32::from_be_bytes(response[4..8].try_into().expect("length checked"));
    if action != UDP_ACTION_CONNECT || response_tx != transaction_id {
        return Err(AppError::UdpTrackerProtocol {
            url: announce_url.to_owned(),
            message: "UDP connect response had unexpected action or transaction ID".into(),
        });
    }

    Ok(i64::from_be_bytes(
        response[8..16].try_into().expect("length checked"),
    ))
}

fn udp_announce(
    socket: &UdpSocket,
    tracker_addr: SocketAddr,
    announce_url: &str,
    connection_id: i64,
    request: &TrackerAnnounce,
) -> Result<TrackerResponse> {
    let transaction_id = build_transaction_id();
    let mut packet = Vec::with_capacity(98);
    packet.extend_from_slice(&connection_id.to_be_bytes());
    packet.extend_from_slice(&UDP_ACTION_ANNOUNCE.to_be_bytes());
    packet.extend_from_slice(&transaction_id.to_be_bytes());
    packet.extend_from_slice(&request.info_hash);
    packet.extend_from_slice(&request.peer_id);
    packet.extend_from_slice(&request.downloaded.to_be_bytes());
    packet.extend_from_slice(&request.left.to_be_bytes());
    packet.extend_from_slice(&request.uploaded.to_be_bytes());
    packet.extend_from_slice(&udp_event_code(request.event).to_be_bytes());
    packet.extend_from_slice(&0_u32.to_be_bytes());
    packet.extend_from_slice(&build_key().to_be_bytes());
    packet.extend_from_slice(&(request.numwant as i32).to_be_bytes());
    packet.extend_from_slice(&request.port.to_be_bytes());

    socket
        .send_to(&packet, tracker_addr)
        .map_err(|err| udp_io_error(announce_url, err))?;

    let mut response = vec![0_u8; 2048];
    let (len, _) = socket
        .recv_from(&mut response)
        .map_err(|err| udp_io_error(announce_url, err))?;
    response.truncate(len);
    if response.len() < 20 {
        return Err(AppError::UdpTrackerProtocol {
            url: announce_url.to_owned(),
            message: "short UDP announce response".into(),
        });
    }

    let action = i32::from_be_bytes(response[0..4].try_into().expect("length checked"));
    let response_tx = i32::from_be_bytes(response[4..8].try_into().expect("length checked"));
    if action != UDP_ACTION_ANNOUNCE || response_tx != transaction_id {
        return Err(AppError::UdpTrackerProtocol {
            url: announce_url.to_owned(),
            message: "UDP announce response had unexpected action or transaction ID".into(),
        });
    }

    let interval = u32::from_be_bytes(response[8..12].try_into().expect("length checked"));
    let peers = parse_compact_peers_v4(&response[20..])?;
    Ok(TrackerResponse {
        interval: Some(interval),
        peers,
        successful_trackers: Vec::new(),
        failures: Vec::new(),
    })
}

#[cfg(test)]
fn parse_tracker_response(body: &[u8]) -> Result<TrackerResponse> {
    parse_tracker_response_with_diagnostics(body, Diagnostics::disabled())
}

fn parse_tracker_response_with_diagnostics(
    body: &[u8],
    diagnostics: Diagnostics,
) -> Result<TrackerResponse> {
    let root = parse_root_dict(body)?;

    if let Some(failure) = root
        .get(b"failure reason")
        .and_then(|value| value.as_bytes())
    {
        let message = String::from_utf8_lossy(failure).into_owned();
        return Err(AppError::TrackerFailure(message));
    }

    let interval = root
        .get_int(b"interval")
        .map(|value| {
            u32::try_from(value).map_err(|_| {
                AppError::InvalidBencode("tracker interval must be a non-negative u32".into())
            })
        })
        .transpose()?;

    let mut peers = Vec::new();
    let mut formats = Vec::new();
    if let Some(raw_peers) = root.get(b"peers") {
        match raw_peers {
            peers_value if peers_value.as_bytes().is_some() => {
                peers.extend(parse_compact_peers_v4(
                    peers_value.as_bytes().expect("checked above"),
                )?);
                formats.push("compact_v4");
            }
            peers_value if peers_value.as_list().is_some() => {
                peers.extend(parse_peer_list(
                    peers_value.as_list().expect("checked above"),
                )?);
                formats.push("list");
            }
            _ => {
                return Err(AppError::InvalidBencode(
                    "tracker peers field must be compact bytes or a list".into(),
                ));
            }
        }
    }

    if let Some(raw_peers6) = root.get(b"peers6") {
        let peers6 = raw_peers6.as_bytes().ok_or_else(|| {
            AppError::InvalidBencode("tracker peers6 field must be compact bytes".into())
        })?;
        peers.extend(parse_compact_peers_v6(peers6)?);
        formats.push("compact_v6");
    }

    diagnostics.emit(
        "tracker_response",
        format!(
            "formats={} peers={}",
            if formats.is_empty() {
                "unknown".to_string()
            } else {
                formats.join(",")
            },
            peers.len()
        ),
    );

    Ok(TrackerResponse {
        interval,
        peers,
        successful_trackers: Vec::new(),
        failures: Vec::new(),
    })
}

fn parse_compact_peers_v4(raw: &[u8]) -> Result<Vec<SocketAddr>> {
    if !raw.len().is_multiple_of(6) {
        return Err(AppError::InvalidBencode(
            "compact peer list length must be a multiple of 6".into(),
        ));
    }

    Ok(raw
        .chunks_exact(6)
        .map(|chunk| {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            SocketAddr::V4(SocketAddrV4::new(ip, port))
        })
        .collect())
}

fn parse_compact_peers_v6(raw: &[u8]) -> Result<Vec<SocketAddr>> {
    if !raw.len().is_multiple_of(18) {
        return Err(AppError::InvalidBencode(
            "compact peers6 list length must be a multiple of 18".into(),
        ));
    }

    Ok(raw
        .chunks_exact(18)
        .map(|chunk| {
            let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&chunk[..16]).expect("length checked"));
            let port = u16::from_be_bytes([chunk[16], chunk[17]]);
            SocketAddr::V6(SocketAddrV6::new(ip, port, 0, 0))
        })
        .collect())
}

fn parse_peer_list(entries: &[crate::bencode::Bencode<'_>]) -> Result<Vec<SocketAddr>> {
    let mut peers = Vec::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        let dict = entry.as_dict().ok_or_else(|| {
            AppError::InvalidBencode(format!("tracker peers[{index}] must be a dictionary"))
        })?;
        let ip_bytes = dict.get_required_bytes(b"ip")?;
        let port_raw = dict.get_required_int(b"port")?;
        let port = u16::try_from(port_raw).map_err(|_| {
            AppError::InvalidBencode(format!("tracker peers[{index}].port must fit u16"))
        })?;

        let ip_text = String::from_utf8_lossy(ip_bytes);
        let ip_addr: IpAddr = ip_text.parse().map_err(|_| {
            AppError::InvalidBencode(format!("tracker peers[{index}] has invalid address"))
        })?;
        let peer = SocketAddr::new(ip_addr, port);
        peers.push(peer);
    }

    Ok(peers)
}

fn build_announce_url(base_url: &str, request: &TrackerAnnounce) -> String {
    let separator = if base_url.contains('?') { '&' } else { '?' };
    let event = request.event.unwrap_or("");
    format!(
        "{base_url}{separator}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact={}&event={event}&numwant={}",
        percent_encode_bytes(&request.info_hash),
        percent_encode_bytes(&request.peer_id),
        request.port,
        request.uploaded,
        request.downloaded,
        request.left,
        if request.compact { 1 } else { 0 },
        request.numwant,
    )
}

fn percent_encode_bytes(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 3);
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => {
                encoded.push(char::from(*byte));
            }
            _ => {
                let _ = write!(&mut encoded, "%{:02X}", byte);
            }
        }
    }
    encoded
}

fn build_peer_id() -> [u8; 20] {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let process_id = std::process::id();
    let raw = format!("-TC0001-{millis:012x}{process_id:04x}");
    let mut peer_id = [b'0'; 20];
    for (index, byte) in raw.bytes().take(20).enumerate() {
        peer_id[index] = byte;
    }
    peer_id
}

fn build_transaction_id() -> i32 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    (now as u64 ^ u64::from(std::process::id())) as i32
}

fn build_key() -> u32 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    now as u32 ^ std::process::id()
}

fn udp_event_code(event: Option<&'static str>) -> i32 {
    match event {
        Some("completed") => 1,
        Some("started") => 2,
        Some("stopped") => 3,
        _ => 0,
    }
}

fn udp_io_error(announce_url: &str, err: io::Error) -> AppError {
    AppError::UdpTrackerProtocol {
        url: announce_url.to_owned(),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TrackerAnnounce, TrackerClient, TrackerEndpoint, build_announce_url,
        parse_compact_peers_v6, parse_tracker_endpoint, parse_tracker_response, udp_event_code,
    };
    use crate::torrent::TorrentMeta;

    #[test]
    fn parses_http_and_udp_tracker_endpoints() {
        assert!(matches!(
            parse_tracker_endpoint("http://tracker.test/announce").unwrap(),
            TrackerEndpoint::Http(_)
        ));
        assert!(matches!(
            parse_tracker_endpoint("udp://127.0.0.1:80/announce").unwrap(),
            TrackerEndpoint::Udp { .. }
        ));
    }

    #[test]
    fn parses_http_tracker_peers_and_peers6() {
        let body = b"d8:intervali60e5:peers6:\x7f\x00\x00\x01\x1a\xe16:peers618:\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\x1a\xe2e";
        let response = parse_tracker_response(body).unwrap();
        assert_eq!(response.peers.len(), 2);
    }

    #[test]
    fn parses_list_style_ipv4_and_ipv6_peers() {
        let body = bencode_dict(vec![
            (b"interval".to_vec(), bencode_int(60)),
            (
                b"peers".to_vec(),
                bencode_list(vec![
                    bencode_dict(vec![
                        (b"ip".to_vec(), bencode_bytes(b"127.0.0.1")),
                        (b"peer id".to_vec(), bencode_bytes(b"-TR4110-abcdefghijklm")),
                        (b"port".to_vec(), bencode_int(6881)),
                    ]),
                    bencode_dict(vec![
                        (b"ip".to_vec(), bencode_bytes(b"2001:db8::1")),
                        (b"peer id".to_vec(), bencode_bytes(b"-TR4110-qrstuvwxyz123")),
                        (b"port".to_vec(), bencode_int(51413)),
                    ]),
                ]),
            ),
        ]);
        let response = parse_tracker_response(&body).unwrap();
        assert_eq!(response.peers.len(), 2);
        assert!(response.peers[0].is_ipv4());
        assert!(response.peers[1].is_ipv6());
    }

    #[test]
    fn compact_peers6_requires_18_byte_chunks() {
        let err = parse_compact_peers_v6(&[0; 17]).unwrap_err().to_string();
        assert!(err.contains("multiple of 18"));
    }

    #[test]
    fn build_http_announce_url_keeps_query_parameters() {
        let torrent =
            TorrentMeta::from_bytes(b"d8:announce19:http://tracker.test4:infod6:lengthi4e4:name8:file.bin12:piece lengthi4e6:pieces20:\x81\xfe\x8b\xfe\x87Wl>\xcb\"Bo\x8eW\x84s\x82\x91z\xcfee").unwrap();
        let announce = TrackerAnnounce::for_torrent(&torrent);
        let url = build_announce_url("http://tracker.test/announce?existing=1", &announce);
        assert!(url.contains("existing=1"));
        assert!(url.contains("info_hash="));
        assert!(url.contains("peer_id="));
        assert!(!url.contains("%25"));
    }

    #[test]
    fn tracker_client_can_be_constructed() {
        let _client = TrackerClient::new();
        assert_eq!(udp_event_code(Some("started")), 2);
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
        entries.sort_by(|(left, _), (right, _)| left.cmp(right));
        let mut encoded = vec![b'd'];
        for (key, value) in entries {
            encoded.extend_from_slice(&bencode_bytes(&key));
            encoded.extend_from_slice(&value);
        }
        encoded.push(b'e');
        encoded
    }
}
