# Interoperability Backlog

This document tracks real-world interoperability gaps with evidence, priority, and the subsystem most likely responsible.

## Current baseline

Confirmed live successes:
- Debian current netinst ISO: single-file HTTP tracker announce, peer discovery, verified piece writes.
- Ubuntu current desktop ISO: single-file HTTPS tracker announce, list-style IPv6 peer parsing, verified piece writes.
- WebTorrent `Big Buck Bunny`: multi-file output, UDP tracker announce, tracker fallback, verified multi-file writes.

Confirmed non-bug finding:
- Ubuntu `24.04.2` desktop ISO is no longer present in Ubuntu's tracker index, so its rejection is tracker inventory/policy rather than a client defect.

## P0

### Improve observability for stalled torrents

Subsystem:
- tracker interoperability
- peer session behavior
- scheduler behavior

Evidence:
- `DOOM Eternal [FitGirl Repack].torrent` parsed successfully but showed no tracker summary, no peer discovery output, and no output tree during manual observation.
- This is exactly the class of torrent where we need fast stage-level visibility instead of guessing.

Current status:
- Partially addressed.
- `--verbose` now emits tracker attempts, successes, failures, peer connection events, piece assignments, retries, worker retirement, tracker refresh, and no-progress markers.

Next work:
- Run the stalled torrent again with `--verbose`.
- Classify the stall as one of:
  - all trackers timing out or failing
  - peers discovered but not connectable
  - peers connect but never advertise needed pieces
  - pieces assigned but no verified progress

## P1

### Compare against Transmission on the same machine

Subsystem:
- cross-cutting interoperability validation

Evidence:
- Live public-swarm tests already show the client works on several torrents.
- We still lack an A/B baseline when `torrent-cli` fails but a mature client succeeds.

Why it matters:
- This is the fastest path to separating protocol bugs from torrent/swarm quality issues.

Next work:
- Add a documented local harness run using:
  - Transmission as the primary reference client
  - `opentracker` or `bittorrent-tracker` for local announces
- Capture:
  - announce result
  - peer count
  - time to first verified piece
  - whether downloads progress steadily

### Expand public smoke-test corpus

Subsystem:
- validation coverage

Evidence:
- We have three known-good live targets.
- We still want one more small legal multi-file torrent to reduce overfitting to `Big Buck Bunny`.

Next work:
- Add one more small legal multi-file torrent to the documented matrix.
- Record expected behavior and known caveats in `TESTING.md`.

## P2

### Retry and refresh policy under weak swarms

Subsystem:
- scheduler behavior

Evidence:
- The scheduler is availability-aware and already performs a single tracker refresh pass.
- Weak swarms and high-churn torrents may still need richer refresh or retry behavior.

Current risk:
- Real torrents with unstable peers may fail even though the pieces are available elsewhere.

Next work:
- Capture verbose logs from weak swarms.
- Determine whether failures come from:
  - insufficient tracker refresh
  - overly aggressive worker retirement
  - piece blacklisting that persists too long

### Long-running stability on large torrents

Subsystem:
- peer session behavior
- scheduler behavior
- storage behavior

Evidence:
- We have successful smoke tests and partial large-torrent runs.
- We do not yet have long-duration evidence across many peers and many hours.

Next work:
- Run at least one long-lived public torrent to completion with `--verbose`.
- Record:
  - worker churn
  - retry counts
  - tracker refresh usage
  - final output integrity

## P3

### Missing protocol features that will explain future failures

Subsystem:
- missing protocol features

Not implemented:
- magnet links
- metadata exchange
- DHT
- PEX
- uTP
- encryption
- resume
- seeding

Implication:
- When torrents rely on these capabilities for discovery, recovery, or compatibility, failure is expected.

Expected first feature after validation:
- resume support

## Classification template

When a new interop failure appears, add it here with:
- torrent name or info hash
- date of observation
- whether the torrent is single-file or multi-file
- tracker schemes involved
- whether any peer connected
- time to first verified piece, if any
- classified subsystem
- one concrete next action
