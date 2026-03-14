# Testing taurus

## Validation model

`taurus` uses a three-layer validation model.

Layer 1: repo-contained correctness
- Run `cargo test` as the fast deterministic baseline.
- Use this layer to lock down parsing, tracker decoding, peer protocol behavior, scheduling, and disk writes.
- Extend it when a real-world failure can be reduced to a minimal reproduction.

Layer 2: local interoperability harness
- Use a local tracker plus a reference client on `localhost` when we need to compare behavior without internet noise.
- Treat this as a required validation layer for interoperability work, not an optional extra.
- Preferred reference order:
  - Transmission first
  - libtorrent `client_test` second
- Preferred tracker harnesses:
  - `opentracker`
  - `bittorrent-tracker`

Layer 3: public swarm smoke tests
- Use a small curated set of legal public torrents to confirm that the client still interoperates with the real network.
- Keep the public matrix intentionally small and repeatable.

## Automated tests

Run the full repo-contained test suite with:

```bash
cargo test
```

This suite does not require internet access, Docker, or externally installed tracker/client binaries.

It currently covers:
- bencode parsing edge cases
- torrent metadata parsing and `info_hash` correctness
- wire message encode/decode round-trips
- piece tracker state transitions and retry accounting
- fake HTTP and UDP tracker announce behavior
- fake peer protocol behavior
- engine scheduling, retry, reassignment, and disk writes
- single-file and multi-file output validation

## CLI diagnostics

Use `--verbose` to print interoperability diagnostics to `stderr` without changing normal progress output on `stdout`.

Example:

```bash
cargo run -- download ./example.torrent --out ./downloads --verbose
```

The current diagnostic stream includes:
- tracker attempts, scheme, latency, and failure reasons
- tracker response format details such as compact/list peers and IPv4/IPv6
- peer connection successes and failures during bootstrap and refresh
- inbound listener bind, accept, reject, and error events
- piece assignment decisions
- web-seed selection and HTTP range request details
- retry, retirement, and piece-unavailable events
- tracker refresh events
- no-progress markers when the client is stalled without a verified piece

When capturing a bug, keep:
- the full `stderr` output from `--verbose`
- the torrent name or info hash
- whether the torrent is single-file or multi-file
- which tracker schemes were attempted
- whether any peer connections succeeded
- time to first verified piece, if any

## Local interoperability harness

This layer is required for meaningful interoperability changes. It is still manual by design, but it is part of the expected developer workflow now.

Required tools on `PATH`:
- `transmission-cli`
- `opentracker`
- `mktorrent`

Verify the toolchain first:

```bash
./scripts/check-interop-tools.sh
```

Recommended setup:
- local tracker: `opentracker` or `bittorrent-tracker`
- reference client: Transmission
- optional second reference: libtorrent `client_test`

Suggested workflow:
1. Generate a local single-file torrent with `mktorrent`.
2. Generate a local multi-file torrent with `mktorrent`.
3. Start the local tracker.
4. Seed both torrents with `transmission-cli`.
5. Run `taurus` against the same `.torrent` with `--verbose`.
4. Confirm:
   - announce succeeds
   - peers are discovered
   - the first verified piece is written
   - the full download completes for a small corpus
5. If behavior diverges from the reference client, save both logs and classify the difference before changing code.

Concrete command outline:

```bash
mkdir -p /tmp/taurus-lab/multi
printf 'hello from taurus\n' > /tmp/taurus-lab/sample.txt
printf 'part-a\n' > /tmp/taurus-lab/multi/a.txt
printf 'part-b\n' > /tmp/taurus-lab/multi/b.txt

mktorrent -a http://127.0.0.1:6969/announce -o /tmp/taurus-lab/sample.torrent /tmp/taurus-lab/sample.txt
mktorrent -a http://127.0.0.1:6969/announce -o /tmp/taurus-lab/multi.torrent /tmp/taurus-lab/multi

opentracker -p 6969 -P 127.0.0.1:6969

transmission-cli /tmp/taurus-lab/sample.torrent
transmission-cli /tmp/taurus-lab/multi.torrent

cargo run -- download /tmp/taurus-lab/sample.torrent --out /tmp/taurus-out --verbose
cargo run -- download /tmp/taurus-lab/multi.torrent --out /tmp/taurus-out --verbose
```

Ubuntu `opentracker` note:
- the packaged tracker is built in whitelist mode
- local torrents will be rejected until their `info_hash` values are added to the whitelist file
- the simplest local setup is:

```bash
python3 - <<'PY'
from pathlib import Path
import hashlib

def parse(data, i=0):
    token = data[i:i+1]
    if token == b'i':
        end = data.index(b'e', i)
        return int(data[i + 1:end]), end + 1
    if token == b'l':
        out = []
        i += 1
        while data[i:i+1] != b'e':
            value, i = parse(data, i)
            out.append(value)
        return out, i + 1
    if token == b'd':
        out = {}
        i += 1
        while data[i:i+1] != b'e':
            key, i = parse(data, i)
            value, i = parse(data, i)
            out[key] = value
        return out, i + 1
    colon = data.index(b':', i)
    length = int(data[i:colon])
    start = colon + 1
    end = start + length
    return data[start:end], end

def info_slice(raw):
    assert raw[:1] == b'd'
    i = 1
    while raw[i:i+1] != b'e':
        key, next_i = parse(raw, i)
        if key == b'info':
            start = next_i
            _, end = parse(raw, start)
            return raw[start:end]
        _, i = parse(raw, next_i)
    raise RuntimeError('missing info dictionary')

entries = []
for path in [Path('/tmp/taurus-lab/sample.torrent'), Path('/tmp/taurus-lab/multi.torrent')]:
    entries.append(hashlib.sha1(info_slice(path.read_bytes())).hexdigest())

Path('/tmp/taurus-lab/whitelist.txt').write_text(''.join(f'{entry}\\n' for entry in entries))
PY

opentracker -d /tmp/taurus-lab -w whitelist.txt -i 127.0.0.1 -p 48171 -P 48171
```

What to compare:
- announce result
- peers discovered
- time to first verified piece
- whether download progress is steady
- worker retries and retirements
- final on-disk bytes

## Public swarm smoke-test matrix

Keep these tests legal, small where possible, and repeatable.

### Known-good targets

`Debian current netinst ISO`
- Validates: single-file output, HTTP tracker announce, real peer discovery, verified piece writes.
- Expected result: verified pieces should download and write successfully.

`Ubuntu current desktop ISO`
- Validates: single-file output, HTTPS tracker announce, list-style peer parsing, IPv6 peer handling.
- Expected result: verified pieces should download and write successfully.

`Big Buck Bunny` from WebTorrent
- Validates: multi-file output, UDP tracker announce, tracker fallback, real peer discovery, verified multi-file writes.
- Expected result: announce succeeds, peers are discovered, verified pieces are written under `<out>/<torrent name>/`.

`One additional small legal multi-file torrent`
- Validates: multi-file disk mapping under a different swarm and tracker mix.
- Expected result: completion is ideal, but verified piece writes are the minimum useful signal.

### Known caveats

`Ubuntu 24.04.2 desktop ISO`
- This torrent is a bad validation target now.
- The tracker rejected it because its info hash is not present in Ubuntu's current tracker index.
- Treat failure on this torrent as stale tracker inventory, not as a client regression.

Random private, stale, or repack torrents
- These are best-effort only.
- Failures can come from tracker policy, dead swarms, private-tracker requirements, or features the client does not implement.

## Manual validation recipes

### Single-file HTTP or HTTPS torrent

```bash
cargo run -- download ./debian-netinst.torrent --out ./downloads --verbose
```

Confirm:
- tracker announce succeeds
- at least one peer connects
- verified piece progress appears
- the output file is created at `./downloads/<torrent name>`

### Multi-file UDP torrent

```bash
cargo run -- download ./big-buck-bunny.torrent --out ./downloads --verbose
```

Confirm:
- at least one UDP tracker succeeds
- peers are discovered
- verified piece progress appears
- files are written under `./downloads/<torrent name>/`

### Local harness comparison

Run the same `.torrent` in:
- `taurus`
- Transmission

Collect:
- `taurus --verbose` output
- tracker logs if using a local tracker
- Transmission session or console logs if available

If Transmission makes progress and `taurus` does not, classify the gap before coding:
- tracker interoperability
- peer session behavior
- scheduler behavior
- storage behavior
- missing protocol feature

## Compatibility table

| Area | Status | Notes |
| --- | --- | --- |
| Single-file HTTP/HTTPS torrents | Validated | Confirmed against live public torrents |
| Multi-file UDP torrents | Validated | Confirmed with real tracker fallback and writes |
| IPv6 tracker peer parsing | Validated | Confirmed against Ubuntu current desktop torrent |
| Local fake tracker/peer harness | Validated | Covered by `cargo test` |
| Local Transmission + opentracker + mktorrent lab | Required | Use before calling interop work complete |
| Random legacy/private/stale torrents | Best-effort | Failures may not indicate a client bug |

## Current unsupported areas

Keep these in mind while interpreting failures:
- magnet support exists, but peer-only bootstrap is still less reliable than mature clients
- no DHT
- no PEX
- no uTP
- no encryption
- resume support is basic and based on re-verifying on-disk pieces
- seeding support is basic and bounded by `--seed-seconds`
- limited swarm robustness compared with mature clients

## Acceptance checklist for future interop work

When adding or changing interoperability behavior, the bar is:
- `cargo test` still passes
- the new behavior is either covered by a regression test or documented as manual-only
- every public smoke test either succeeds or fails with an explained, logged reason
- new failures are written down in [INTEROP_BACKLOG.md](./INTEROP_BACKLOG.md) instead of left as ad hoc notes
