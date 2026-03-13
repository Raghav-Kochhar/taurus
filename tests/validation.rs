mod common;

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;

use common::{
    FakeInboundPeer, FakePeer, FakeTracker, FakeUdpTracker, FakeWebSeed, PeerBehavior,
    build_multi_file_torrent_bytes, build_multi_file_torrent_with_webseeds,
    build_single_file_torrent_bytes, build_single_file_torrent_with_webseeds, localhost_ipv6,
    piece_slices, temp_dir,
};
use torrent_cli::disk::DiskWriter;
use torrent_cli::engine::DownloadEngine;
use torrent_cli::peer::PeerSession;
use torrent_cli::pieces::PieceTracker;
use torrent_cli::torrent::TorrentMeta;
use torrent_cli::tracker::{TrackerAnnounce, TrackerClient, TrackerResponse};

#[test]
fn tracker_announce_succeeds_against_fake_tracker() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = listener.local_addr().unwrap();
    drop(listener);
    let tracker = FakeTracker::success(vec![peer_addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "sample.bin", 4, b"abcd");
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();

    assert_eq!(response.peers, vec![peer_addr]);
    assert_eq!(response.interval, Some(60));
}

#[test]
fn tracker_failure_response_is_reported() {
    let tracker = FakeTracker::failure("bad request");
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "sample.bin", 4, b"abcd");
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let err = TrackerClient::new()
        .announce_all(&meta, &TrackerAnnounce::for_torrent(&meta))
        .unwrap_err()
        .to_string();

    assert!(err.contains("bad request"));
}

#[test]
fn mixed_tracker_fallback_aggregates_successes() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = listener.local_addr().unwrap();
    drop(listener);
    let failing = FakeTracker::failure("unauthorized");
    let succeeding = FakeTracker::success(vec![peer_addr]);
    let torrent_bytes = build_multi_file_torrent_bytes(
        failing.announce_url(),
        &[succeeding.announce_url()],
        "bundle",
        4,
        vec![(PathBuf::from("file.bin"), b"abcd".to_vec())],
    );
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let response = TrackerClient::new()
        .announce_all(&meta, &TrackerAnnounce::for_torrent(&meta))
        .unwrap();

    assert_eq!(response.peers, vec![peer_addr]);
    assert_eq!(response.successful_trackers.len(), 1);
    assert_eq!(response.failures.len(), 1);
}

#[test]
fn web_seed_single_file_fallback_completes_without_peers() {
    let data = b"abcd".to_vec();
    let web_seed = FakeWebSeed::single_file("webseed.bin", data.clone());
    let torrent_bytes = build_single_file_torrent_with_webseeds(
        "http://tracker.test/announce",
        &[web_seed.url()],
        "webseed.bin",
        4,
        &data,
    );
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerResponse {
        interval: Some(60),
        peers: vec![],
        successful_trackers: vec!["http://tracker.test/announce".to_string()],
        failures: vec![],
    };
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("webseed.bin")).unwrap(), data);
}

#[test]
fn web_seed_multi_file_fallback_completes_without_peers() {
    let files = vec![
        (PathBuf::from("disc1").join("a.bin"), b"abc".to_vec()),
        (
            PathBuf::from("disc1").join("nested").join("b.bin"),
            b"defgh".to_vec(),
        ),
    ];
    let web_seed = FakeWebSeed::multi_file("bundle", files.clone());
    let torrent_bytes = build_multi_file_torrent_with_webseeds(
        "http://tracker.test/announce",
        &[web_seed.url()],
        "bundle",
        4,
        files.clone(),
    );
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerResponse {
        interval: Some(60),
        peers: vec![],
        successful_trackers: vec!["http://tracker.test/announce".to_string()],
        failures: vec![],
    };
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta, &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(
        fs::read(temp.path().join("bundle/disc1/a.bin")).unwrap(),
        b"abc"
    );
    assert_eq!(
        fs::read(temp.path().join("bundle/disc1/nested/b.bin")).unwrap(),
        b"defgh"
    );
}

#[test]
fn udp_tracker_announce_succeeds_against_fake_tracker() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer_addr = listener.local_addr().unwrap();
    drop(listener);
    let tracker = FakeUdpTracker::success(vec![peer_addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "sample.bin", 4, b"abcd");
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let response = TrackerClient::new()
        .announce_all(&meta, &TrackerAnnounce::for_torrent(&meta))
        .unwrap();

    assert_eq!(response.peers, vec![peer_addr]);
}

#[test]
fn tracker_parses_peers6_without_failing() {
    let tracker = FakeTracker::success_with_peers6(vec![], vec![localhost_ipv6(6881)]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "v6.bin", 4, b"abcd");
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();

    let response = TrackerClient::new()
        .announce_all(&meta, &TrackerAnnounce::for_torrent(&meta))
        .unwrap();

    assert_eq!(response.peers.len(), 1);
    assert!(response.peers[0].is_ipv6());
}

#[test]
fn end_to_end_single_piece_download_and_write_succeeds() {
    let data = b"abcd".to_vec();
    let peer = FakePeer::spawn(vec![data.clone()], 1, PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![peer.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "single.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    let mut progress = Vec::new();
    engine
        .download_with_progress(|entry| progress.push(entry))
        .unwrap();

    let output = temp.path().join("single.bin");
    assert_eq!(fs::read(output).unwrap(), data);
    assert_eq!(engine.summary().completed_pieces, 1);
    assert_eq!(progress.len(), 1);
}

#[test]
fn multi_piece_download_writes_full_file() {
    let data = b"abcdefghijk".to_vec();
    let pieces = piece_slices(&data, 4);
    let peer_a = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::Good);
    let peer_b = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![peer_a.addr, peer_b.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "multi.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("multi.bin")).unwrap(), data);
    assert_eq!(engine.summary().completed_pieces, 3);
}

#[test]
fn multi_file_download_writes_full_tree() {
    let files = vec![
        (PathBuf::from("dir").join("a.bin"), b"abc".to_vec()),
        (
            PathBuf::from("dir").join("nested").join("b.bin"),
            b"defgh".to_vec(),
        ),
    ];
    let data = files
        .iter()
        .flat_map(|(_, bytes)| bytes.clone())
        .collect::<Vec<_>>();
    let pieces = piece_slices(&data, 4);
    let peer = FakePeer::spawn(pieces, 2, PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![peer.addr]);
    let torrent_bytes =
        build_multi_file_torrent_bytes(tracker.announce_url(), &[], "bundle", 4, files.clone());
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta, &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(
        fs::read(temp.path().join("bundle/dir/a.bin")).unwrap(),
        b"abc"
    );
    assert_eq!(
        fs::read(temp.path().join("bundle/dir/nested/b.bin")).unwrap(),
        b"defgh"
    );
}

#[test]
fn peer_without_target_piece_is_reported() {
    let data = b"abcd".to_vec();
    let peer = FakePeer::spawn(vec![data.clone()], 1, PeerBehavior::NoPieces);
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "none.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let mut session = PeerSession::connect(peer.addr, &meta, announce.peer_id).unwrap();
    let err = session.download_piece(&meta, 0).unwrap_err();

    assert!(format!("{err:?}").contains("PieceUnavailable"));
}

#[test]
fn peer_that_never_unchokes_fails_download() {
    let data = b"abcd".to_vec();
    let peer = FakePeer::spawn(vec![data.clone()], 1, PeerBehavior::NeverUnchoke);
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "stall.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let mut session = PeerSession::connect(peer.addr, &meta, announce.peer_id).unwrap();
    let err = format!("{:?}", session.download_piece(&meta, 0).unwrap_err());

    assert!(err.contains("Retryable") || err.contains("Fatal"), "{err}");
}

#[test]
fn stalled_peer_is_retried_and_reassigned() {
    let data = b"abcdefgh".to_vec();
    let pieces = piece_slices(&data, 4);
    let stalled_peer = FakePeer::spawn(pieces.clone(), 2, PeerBehavior::StallAfterInterested);
    let good_peer = FakePeer::spawn(pieces.clone(), 2, PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![stalled_peer.addr, good_peer.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "stalled.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("stalled.bin")).unwrap(), data);
}

#[test]
fn stalled_peer_falls_back_to_web_seed() {
    let data = b"abcdefgh".to_vec();
    let pieces = piece_slices(&data, 4);
    let stalled_peer = FakePeer::spawn(pieces, 2, PeerBehavior::StallAfterInterested);
    let web_seed = FakeWebSeed::single_file("stalled-webseed.bin", data.clone());
    let torrent_bytes = build_single_file_torrent_with_webseeds(
        "http://tracker.test/announce",
        &[web_seed.url()],
        "stalled-webseed.bin",
        4,
        &data,
    );
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let mut announce = TrackerAnnounce::for_torrent(&meta);
    announce.port = ephemeral_port();
    let response = TrackerResponse {
        interval: Some(60),
        peers: vec![stalled_peer.addr],
        successful_trackers: vec!["http://tracker.test/announce".to_string()],
        failures: vec![],
    };
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta, &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("stalled-webseed.bin")).unwrap(), data);
}

#[test]
fn wrong_block_metadata_is_rejected() {
    let data = b"abcd".to_vec();
    let peer = FakePeer::spawn(vec![data.clone()], 1, PeerBehavior::WrongBlockMetadata);
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "wrong.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let mut session = PeerSession::connect(peer.addr, &meta, announce.peer_id).unwrap();
    let err = format!("{:?}", session.download_piece(&meta, 0).unwrap_err());

    assert!(err.contains("Retryable"));
}

#[test]
fn bad_piece_data_causes_sha_failure() {
    let data = b"abcd".to_vec();
    let peer = FakePeer::spawn(vec![data.clone()], 1, PeerBehavior::CorruptData);
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "corrupt.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let mut session = PeerSession::connect(peer.addr, &meta, announce.peer_id).unwrap();
    let err = format!("{:?}", session.download_piece(&meta, 0).unwrap_err());

    assert!(err.contains("Retryable"));
}

#[test]
fn failed_worker_reassigns_piece_to_remaining_worker() {
    let data = b"abcdefghijk".to_vec();
    let pieces = piece_slices(&data, 4);
    let bad_peer = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::CorruptData);
    let good_peer = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![bad_peer.addr, good_peer.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "retry.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("retry.bin")).unwrap(), data);
    assert_eq!(engine.summary().completed_pieces, 3);
}

#[test]
fn partial_availability_swarm_completes_download() {
    let data = b"abcdefghijk".to_vec();
    let pieces = piece_slices(&data, 4);
    let peer_a = FakePeer::spawn_with_available(pieces.clone(), 3, vec![0, 1], PeerBehavior::Good);
    let peer_b = FakePeer::spawn_with_available(pieces.clone(), 3, vec![2], PeerBehavior::Good);
    let tracker = FakeTracker::success(vec![peer_a.addr, peer_b.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "parts.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let mut engine = DownloadEngine::new(meta.clone(), &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("parts.bin")).unwrap(), data);
}

#[test]
fn all_workers_failing_stops_download() {
    let data = b"abcdefghijk".to_vec();
    let pieces = piece_slices(&data, 4);
    let bad_a = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::CorruptData);
    let bad_b = FakePeer::spawn(pieces.clone(), 3, PeerBehavior::WrongBlockMetadata);
    let tracker = FakeTracker::success(vec![bad_a.addr, bad_b.addr]);
    let torrent_bytes =
        build_single_file_torrent_bytes(tracker.announce_url(), "fail.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let announce = TrackerAnnounce::for_torrent(&meta);
    let response = TrackerClient::new().announce_all(&meta, &announce).unwrap();
    let temp = temp_dir();

    let err = DownloadEngine::new(meta.clone(), &response, announce, temp.path())
        .unwrap()
        .download_with_progress(|_| {})
        .unwrap_err()
        .to_string();

    assert!(!err.is_empty());
}

#[test]
fn inbound_peer_is_accepted_and_download_completes() {
    let data = b"abcdefgh".to_vec();
    let pieces = piece_slices(&data, 4);
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "inbound.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let mut announce = TrackerAnnounce::for_torrent(&meta);
    announce.port = ephemeral_port();
    let response = TrackerResponse {
        interval: Some(60),
        peers: vec![],
        successful_trackers: vec!["http://tracker.test/announce".to_string()],
        failures: vec![],
    };
    let temp = temp_dir();
    let _inbound = FakeInboundPeer::spawn(
        std::net::SocketAddr::from(([127, 0, 0, 1], announce.port)),
        pieces,
        2,
        meta.info_hash,
    );

    let mut engine = DownloadEngine::new(meta, &response, announce, temp.path()).unwrap();
    engine.download_with_progress(|_| {}).unwrap();

    assert_eq!(fs::read(temp.path().join("inbound.bin")).unwrap(), data);
}

#[test]
fn inbound_peer_with_wrong_info_hash_is_rejected_cleanly() {
    let data = b"abcdefgh".to_vec();
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "reject.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let mut announce = TrackerAnnounce::for_torrent(&meta);
    announce.port = ephemeral_port();
    let response = TrackerResponse {
        interval: Some(60),
        peers: vec![],
        successful_trackers: vec!["http://tracker.test/announce".to_string()],
        failures: vec![],
    };
    let temp = temp_dir();
    let mut wrong_hash = meta.info_hash;
    wrong_hash[0] ^= 0xFF;
    let _inbound = FakeInboundPeer::spawn_with_info_hash(
        std::net::SocketAddr::from(([127, 0, 0, 1], announce.port)),
        piece_slices(&data, 4),
        2,
        wrong_hash,
        meta.info_hash,
    );

    let err = DownloadEngine::new(meta, &response, announce, temp.path())
        .unwrap()
        .download_with_progress(|_| {})
        .unwrap_err()
        .to_string();

    assert!(!err.is_empty());
}

#[test]
fn disk_writer_prepares_and_writes_single_file_output() {
    let data = b"abcdefghijk".to_vec();
    let torrent_bytes =
        build_single_file_torrent_bytes("http://tracker.test/announce", "disk.bin", 4, &data);
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let temp = temp_dir();

    let output = DiskWriter::prepare_output(&meta, temp.path()).unwrap();
    let first = DiskWriter::write_verified_piece(&output, &meta, 0, b"abcd").unwrap();
    let third = DiskWriter::write_verified_piece(&output, &meta, 2, b"ijk").unwrap();

    assert_eq!(first.offset, 0);
    assert_eq!(third.offset, 8);
    let written = fs::read(temp.path().join("disk.bin")).unwrap();
    assert_eq!(written.len(), 11);
    assert_eq!(&written[..4], b"abcd");
    assert_eq!(&written[8..11], b"ijk");
}

#[test]
fn disk_writer_splits_piece_across_multiple_files() {
    let meta = TorrentMeta::from_bytes(&build_multi_file_torrent_bytes(
        "http://tracker.test/announce",
        &[],
        "bundle",
        4,
        vec![
            (PathBuf::from("a.bin"), b"ab".to_vec()),
            (PathBuf::from("nested").join("b.bin"), b"cdef".to_vec()),
        ],
    ))
    .unwrap();
    let temp = temp_dir();
    let output = DiskWriter::prepare_output(&meta, temp.path()).unwrap();

    DiskWriter::write_verified_piece(&output, &meta, 0, b"abcd").unwrap();

    assert_eq!(fs::read(temp.path().join("bundle/a.bin")).unwrap(), b"ab");
    let nested = fs::read(temp.path().join("bundle/nested/b.bin")).unwrap();
    assert_eq!(&nested[..2], b"cd");
}

#[test]
fn piece_tracker_retry_limit_is_enforced() {
    let torrent_bytes = build_single_file_torrent_bytes(
        "http://tracker.test/announce",
        "track.bin",
        4,
        b"abcdefgh",
    );
    let meta = TorrentMeta::from_bytes(&torrent_bytes).unwrap();
    let mut tracker = PieceTracker::new(&meta);

    tracker.mark_in_progress(0).unwrap();
    tracker.reset_missing(0).unwrap();
    tracker.mark_in_progress(0).unwrap();
    tracker.reset_missing(0).unwrap();
    tracker.mark_in_progress(0).unwrap();

    assert_eq!(tracker.attempts(0).unwrap(), 3);
    assert!(!tracker.can_retry(0).unwrap());
}

fn ephemeral_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}
