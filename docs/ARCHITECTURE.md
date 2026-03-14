# taurus Architecture

## Document purpose

This document captures the architecture for `taurus`, a BitTorrent client implemented as a Rust CLI application.

It exists to answer four questions before implementation grows:

1. What are we building?
2. Why are we building it this way?
3. What is in scope for the first working version?
4. What architectural choices will keep the codebase small, correct, and extendable?

This is a living document. It should be updated when the design changes in a meaningful way.

## Project summary

`taurus` aims to be the smallest real torrent client that is still architecturally sound.

The first version is not trying to compete with mature torrent clients. It is trying to:

- parse a `.torrent` file
- contact HTTP or UDP trackers
- connect to peers over TCP
- download pieces
- verify piece integrity
- write the resulting data to disk
- report progress in a CLI-friendly way

The client should be understandable, testable, and built on clear protocol boundaries. It should also interoperate with common real-world torrents instead of only narrowly controlled fixtures.

## Why this product shape

### Why a CLI

A CLI is the lowest-complexity usable interface for this project.

The BitTorrent protocol is already a non-trivial systems problem:

- bencode parsing
- tracker communication
- TCP peer sessions
- message framing
- piece scheduling
- SHA-1 verification
- disk layout and file writes
- failure handling and retries

Adding a GUI or web interface at the start would introduce a second major problem: UI state, presentation, packaging, and additional application structure that does not help implement the protocol itself.

The CLI keeps the project focused on the actual hard part.

### Why Rust

Rust is a deliberate engineering choice for this kind of software.

Key reasons:

- memory safety without garbage collection
- strong correctness guarantees around shared state and concurrency
- good async support for peer networking
- high performance for hashing, I/O, and protocol parsing
- good fit for long-running networked systems code

Rust is not necessarily the fastest language for reaching a first prototype. A language like Go could reduce initial development friction. We are still choosing Rust because we want the project to grow from a solid low-level foundation rather than optimize only for shortest time-to-demo.

## Product philosophy

The main principle is:

Build the narrowest useful client first, then expand protocol coverage only after the core download loop is correct.

This matters because torrent clients become complex quickly. The biggest risk is not lack of features. The biggest risk is trying to support too much of the ecosystem before the core protocol flow is reliable.

## Primary goals

- Build a working BitTorrent downloader for `.torrent` files.
- Keep the architecture small enough for a single developer to reason about.
- Favor correctness over feature breadth.
- Separate protocol boundaries cleanly so future features can be added incrementally.
- Make the MVP usable from a terminal without requiring any UI beyond text output.

## Non-goals for the current scope

These are explicitly out of scope for the current implementation:

- DHT
- peer exchange (PEX)
- uTP
- protocol encryption
- rate limiting
- advanced peer selection strategies
- rich TUI or GUI output
- daemon mode
- remote control API
- full parity with existing torrent clients

If a design decision helps one of these future features without complicating the MVP, we should preserve that option. If it makes the MVP harder, it should be deferred.

## Core downloader definition

The minimum viable product should support the following end-to-end flow:

1. Read a `.torrent` file from disk.
2. Parse bencoded metadata.
3. Extract the tracker URL and info dictionary.
4. Compute the torrent `info_hash`.
5. Announce to one or more HTTP/UDP trackers.
6. Parse the returned peer list.
7. Connect to peers over TCP.
8. Perform the BitTorrent handshake.
9. Exchange the basic peer wire messages needed for downloading.
10. Request blocks.
11. Reassemble pieces.
12. Verify each piece against the expected SHA-1 hash.
13. Write verified data to disk.
14. Print progress and completion status to the terminal.

## Current constraints

To keep the implementation realistic and maintainable, the current implementation intentionally limits scope:

- HTTP and UDP trackers only
- TCP peers only
- basic text progress logging
- simple scheduling and recovery policies compared with mature clients
- single output process with no background daemon

Even with recent improvements, `taurus` is still intentionally conservative:

- magnet support exists, but peer-only magnet bootstrap remains less reliable than mature clients
- no DHT, PEX, uTP, or encryption
- resume support is basic and based on re-verifying on-disk pieces
- seeding support is basic and bounded by `--seed-seconds`

## User experience target

The first command shape should stay simple. A likely initial interface is:

```bash
taurus download ./ubuntu.torrent --out ./downloads
```

A minimal expected UX:

- validate arguments
- print torrent metadata summary
- show tracker contact status
- show number of peers discovered
- show download progress
- exit non-zero on failure
- exit zero when download completes successfully

The CLI is not meant to be fancy. It is meant to be predictable and scriptable.

## Core architecture

The smallest sane architecture is a single process with one central coordinator.

### Design principle

One component should own the global truth about download state.

That component is the download engine or coordinator. It decides:

- which pieces are missing
- which blocks are currently in flight
- which peers are connected
- which peer should be asked for the next block
- when a piece is complete
- when a piece must be retried
- when the download is finished

Peer tasks should not own shared global state directly. Each peer should manage only its own connection state and report events back to the engine.

This keeps concurrency manageable in Rust and avoids complicated shared mutable state across tasks.

## Module layout

The initial project should be organized around protocol boundaries and responsibilities rather than around broad utility buckets.

Suggested layout:

```text
src/
  main.rs
  cli.rs
  torrent.rs
  tracker.rs
  wire.rs
  peer.rs
  pieces.rs
  disk.rs
  engine.rs
  error.rs
```

### `main.rs`

Entry point.

Responsibilities:

- initialize logging
- parse CLI args
- call the main download workflow
- map errors to user-facing exit codes

### `cli.rs`

Command-line argument parsing.

Responsibilities:

- define commands and flags
- validate required input
- expose a simple typed config to the rest of the program

### `torrent.rs`

Torrent metadata parsing and modeling.

Responsibilities:

- parse bencoded `.torrent` files
- extract announce URL
- extract info dictionary
- compute `info_hash`
- expose piece hashes, piece length, and file metadata

### `tracker.rs`

Tracker communication.

Responsibilities:

- build HTTP and UDP announce requests
- encode query parameters correctly
- parse tracker responses
- normalize IPv4 and IPv6 peer lists into usable socket addresses
- fall back across `announce` and `announce-list` tracker candidates

### `wire.rs`

BitTorrent peer wire protocol primitives.

Responsibilities:

- encode and decode handshake frames
- encode and decode standard peer messages
- provide safe typed representations for wire messages

### `peer.rs`

One peer connection per task.

Responsibilities:

- open a TCP connection
- perform handshake
- receive bitfield and have messages
- manage choke and interest state
- send requests as instructed by the engine
- forward received blocks and state changes back to the engine

### `pieces.rs`

Piece and block bookkeeping.

Responsibilities:

- represent piece completeness
- track which blocks are missing, in-flight, or complete
- assemble blocks into pieces
- verify piece SHA-1 hashes
- requeue failed pieces

### `disk.rs`

Disk output and file layout.

Responsibilities:

- create output files and directories as needed
- map verified piece data to file offsets
- split writes safely across multi-file boundaries
- enforce safe relative paths for torrent file layouts

### `engine.rs`

Central coordinator for the download.

Responsibilities:

- own global state
- spawn peer tasks
- receive peer events
- assign blocks to peers
- handle retries and completion
- update progress reporting

### `error.rs`

Shared error types.

Responsibilities:

- provide consistent typed errors across modules
- keep user-facing error reporting readable

## Runtime model

The preferred execution model is asynchronous and event-driven.

Use `tokio` for:

- TCP networking
- task spawning
- timers and timeouts
- async file and channel coordination where appropriate

The runtime model should look like this:

1. Parse CLI arguments.
2. Load and parse torrent metadata.
3. Announce to the tracker.
4. Initialize piece state.
5. Create disk writer state.
6. Spawn a limited number of peer tasks.
7. Let peer tasks emit events to the engine.
8. Let the engine decide what to request next.
9. Verify and persist completed pieces.
10. Exit cleanly when all pieces are complete or fail with a clear error.

## Concurrency model

Concurrency should be explicit and conservative.

Recommended approach:

- one central engine task
- one task per connected peer
- channel-based communication between the engine and peers

This gives a clean ownership model:

- engine owns global scheduling state
- peer owns socket state
- disk layer owns write logic

The engine should be the only place where cross-peer download decisions are made.

## Core data model

These are reasonable starting types for the MVP:

```rust
struct TorrentMeta {
    announce: String,
    info_hash: [u8; 20],
    piece_length: u32,
    piece_hashes: Vec<[u8; 20]>,
    total_length: u64,
    name: String,
}

struct Block {
    piece: u32,
    offset: u32,
    len: u32,
}

enum PeerEvent {
    Bitfield(Vec<bool>),
    Have(u32),
    Unchoked,
    Choked,
    BlockReceived { block: Block, data: bytes::Bytes },
    Disconnected,
}

enum PeerCmd {
    Request(Block),
    Shutdown,
}
```

These types may change as the codebase evolves, but they express the right ownership boundaries:

- metadata is parsed once and shared read-only
- blocks are the scheduling unit
- peers talk to the engine through events and commands

## Piece selection strategy

The first implementation should use the simplest reasonable scheduling strategy.

Recommended initial behavior:

- download sequentially by piece index
- within a piece, request blocks in ascending offset order
- only request from peers that advertise the piece

This is not optimal for swarm efficiency, but it is easy to reason about and debug.

Smarter strategies like rarest-first can be added later after correctness is established.

## Disk strategy

The disk layer should write only verified pieces, not partially received data, in the first version.

This has several advantages:

- simpler recovery semantics
- easier reasoning about corruption
- no need for partial file state bookkeeping
- fewer edge cases during early implementation

The tradeoff is higher memory use while assembling a piece. That is acceptable for an MVP.

## Protocol features required for the MVP

At minimum, the peer protocol implementation needs:

- handshake
- keep-alive handling
- choke and unchoke handling
- interested message
- bitfield parsing
- have parsing
- request message
- piece message

Optional for the MVP:

- cancel
- not interested
- request pipelining beyond the simplest form

The tracker side needs:

- HTTP announce
- UDP announce (BEP 15 minimum flow)
- compact IPv4/IPv6 peer list parsing if returned
- basic failure message handling
- fallback across tracker candidates

## Dependency strategy

A reasonable starting dependency set is:

- `tokio` for async runtime and networking
- `clap` for CLI parsing
- `bytes` for efficient message buffers
- `reqwest` for HTTP tracker requests
- `sha1` for piece verification
- a small in-tree bencode implementation for torrent parsing and exact `info_hash` control
- `thiserror` for structured errors
- `tracing` for logging and diagnostics

We should keep the dependency set intentionally small. The protocol logic is the core value here, not framework integration.

## Error handling philosophy

Errors should be typed internally and simple externally.

User-facing failures should answer:

- what failed
- at which stage it failed
- whether the failure is likely local, network-related, or torrent-related

Examples:

- invalid torrent metadata
- tracker announce failed
- no peers available
- peer handshake rejected
- piece hash mismatch
- disk write failed

## Logging and observability

The initial implementation should include lightweight structured logging.

Useful events to log:

- torrent metadata loaded
- tracker announce started and completed
- per-tracker success and failure with latency and peer count
- peer connected and disconnected
- peer handshake failures
- piece assignment decisions
- piece requested
- piece verified
- piece rejected due to hash mismatch
- retries, worker retirement, and tracker refresh events
- no-progress markers for stalled downloads
- download completed

The CLI can remain concise while logs remain detailed enough for debugging.

The current implementation exposes this through a `--verbose` flag that writes interoperability diagnostics to `stderr`.

## Testing strategy

The project should use a layered testing approach.

Unit tests:

- bencode parsing helpers
- tracker response parsing
- wire message encode and decode
- piece assembly and SHA-1 verification
- file offset calculations

Integration tests:

- parse a real `.torrent` sample
- validate tracker URL construction
- simulate peer message flows against a local test peer or fixtures

Manual testing:

- download a known small public-domain or otherwise safe test torrent
- verify the final file hash matches the expected content

Interoperability validation:

- keep `cargo test` as the deterministic baseline
- maintain a small public-swarm smoke-test matrix
- compare against a mature client such as Transmission when behavior diverges
- record findings in a backlog instead of relying on ad hoc notes

The most protocol-sensitive logic should be tested first: wire parsing, hashing, and piece state transitions.

## Implementation phases

The safest build order is incremental.

### Phase 1: Metadata parsing

Deliverables:

- CLI accepts a torrent path
- parse `.torrent` file
- print torrent summary
- compute and verify `info_hash` generation path

### Phase 2: Tracker client

Deliverables:

- HTTP announce
- parse peer list
- print discovered peers

### Phase 3: Peer wire protocol basics

Deliverables:

- connect to a peer
- complete handshake
- parse bitfield and basic peer messages

### Phase 4: Single block and single piece download

Deliverables:

- request one block
- assemble a full piece
- verify SHA-1

### Phase 5: Disk output

Deliverables:

- write verified piece to disk
- produce a usable downloaded file

### Phase 6: Multi-peer coordination

Deliverables:

- spawn several peers
- assign blocks from the engine
- track progress centrally

### Phase 7: Stability pass

Deliverables:

- timeouts
- retries
- cleaner error messages
- basic edge-case handling

## Success criteria for the first milestone

The first milestone is successful if all of the following are true:

- the program accepts a valid `.torrent` file
- it can contact an HTTP tracker and discover peers
- it can download the content from at least one reachable peer
- every completed piece is hash-verified
- the final output is written correctly to disk
- the user can observe progress and final completion from the CLI

## Future roadmap

After the MVP is stable, likely extensions are:

- resume support
- seeding after completion
- better piece selection
- magnet link support
- DHT and PEX
- rate limiting
- a richer terminal UI if needed

These should be added only after the current architecture proves stable under real downloads.

## Key architectural decisions summary

- We are building a CLI because it minimizes non-protocol complexity.
- We are using Rust because correctness, memory safety, and systems-level control matter more than fastest prototype time.
- We are explicitly limiting feature scope because protocol correctness is the real difficulty.
- We are using a central engine with isolated peer tasks because it is the smallest concurrency model that stays maintainable in Rust.
- We are favoring simple sequential scheduling first because debugability matters more than optimal swarm performance.
- We are deferring advanced torrent ecosystem features until the core downloader works reliably.

## Current status

Current status:

- `.torrent` metadata parsing implemented
- HTTP and UDP tracker announce implemented, including `announce-list` fallback and `peers6`
- single-file and multi-file disk output implemented
- single-file and multi-file web-seed fallback implemented from `url-list`
- central worker-based engine implemented with availability-aware scheduling
- inbound peer listener support implemented for the active torrent
- repo-contained validation suite implemented
- `--verbose` diagnostics implemented for interoperability work
- local interoperability lab documented as a required validation layer for interop changes

Confirmed live validation:

- Debian current netinst ISO: successful single-file HTTP download path
- Ubuntu current desktop ISO: successful HTTPS and IPv6 peer handling path
- WebTorrent `Big Buck Bunny`: successful UDP tracker and multi-file output path

Remaining major gaps relative to a mature client:

- resume support
- seeding after completion
- magnet links
- DHT / PEX / uTP / encryption
- smarter block-level scheduling and broader real-world interoperability hardening
