# Testing torrent-cli

## Automated tests

Run the full repo-contained test suite with:

```bash
cargo test
```

This suite does not require internet access, Docker, or externally installed tracker/client binaries.

It covers:

- bencode parsing edge cases
- torrent metadata parsing and `info_hash` correctness
- wire message encode/decode round-trips
- piece tracker state transitions and retry accounting
- fake HTTP tracker announce behavior
- fake peer protocol behavior
- engine scheduling, retry, reassignment, and disk writes

## Manual validation

The current client can only be expected to work with:

- `.torrent` files
- single-file and multi-file torrents for disk output
- HTTP/HTTPS and UDP trackers

A safe manual validation flow is:

1. Pick a small single-file torrent you are allowed to download.
2. Run the client against it:

```bash
cargo run -- download ./example.torrent --out ./downloads
```

3. Confirm:
   - tracker announce succeeds
   - piece progress lines appear
   - the output file is created
   - the final output content matches the expected file

For a multi-file torrent, confirm the client creates `<out>/<torrent name>/...` and that each file under that tree matches the expected bytes.

For a UDP-tracker torrent, confirm tracker discovery succeeds before peer download begins. If the torrent also contains HTTP trackers, the client may fall back across tracker candidates and still succeed.

## Optional manual interoperability checks

These are useful, but intentionally not required by the repo test suite:

- local tracker harnesses such as `bittorrent-tracker` or `opentracker`
- reference clients such as Transmission or a libtorrent-based client
- external diagnostics such as TORRENTDYNE

Use these to compare behavior and capture interoperability bugs against real implementations.

## Current limitations

Keep these in mind while interpreting failures:

- no magnet support
- no resume support
- no seeding support
- limited swarm robustness compared with mature clients
