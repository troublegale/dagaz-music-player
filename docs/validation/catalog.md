# Catalog checkpoint

Executed on the development Windows host against loopback HTTP, SQLite WAL and
an isolated local RustFS bucket. These are debug builds, not VPS measurements.

- Real tagged FLAC imports: Cyrillic search and literal FTS punctuation, stable
  artist IDs, same-name albums with different album credits, disc/track ordering.
- Playlist duplicate occurrences, paging, stale-revision/cursor conflicts,
  idempotent retries, rejected missing tracks without partial changes, deletion
  of all occurrences and tombstones for unused artists/albums.
- Snapshot paged across concurrent creation, update, deletion and server restart,
  then delta replay by sequence: resulting reference catalog equals the server.
  Expired journal floors and changed generations return 410.
- `cargo test --workspace`: 29 tests pass; the large measurement is opt-in.
- `cargo clippy --workspace --all-targets -- -D warnings` and format check pass.

Explicit measurement:

```text
cargo test -p dagaz-server --test library catalog_pages_one_hundred_thousand_tracks -- --ignored --nocapture
```

100,000 synthetic metadata rows (not 100,000 audio imports): insertion/indexing
2.159 s; 200 track-list HTTP pages 3.034 s; exact FTS search 21.75 ms; 200 snapshot
HTTP pages 10.094 s. Each response holds at most 500 records. The test checks
monotonic IDs and exact counts without accumulating the catalog in client RAM.
Total process RAM was not profiled. R2 remains responsible for release/VPS
performance and larger hostile-input measurements.

Journal pruning, restore-generation rotation and physical object cleanup are
S8 work. The server currently retains the changes journal.

## Playback coordination and events (S7)

`GET /api/v1/events` upgrades a Bearer-authenticated connection. A new
connection first receives `{"type":"playback_state","state":...}`. A second
connection for the same device replaces the previous socket. Clients use
`device_presence` (`device_id`, `online`) and `GET /devices` for presence.
`catalog_changed` signals clients to fetch `/changes`; `job_changed` carries
`job_id` for status lookup. After reconnect, clients fetch missed catalog
changes from their stored cursor.

On transfer, the target receives `prepare` (`operation_id`, current `epoch`,
proposed `state`) and responds with a `ready` acknowledgement. The source then
receives `stop` with the same operation and epoch, and responds with
`stopped` and the actual `position_ms`. The server saves the new owner and
epoch in a paused state, then sends `start` with the intended playback state
to the target. An accepted `started` acknowledgement commits that playback
state. The clients deduplicate phase handling by operation ID and epoch.

`POST /playback/commands` returns the state at acceptance. During a handoff,
the final state comes through `playback_state` or `GET /playback`. Replaying an
accepted operation returns its original response. `transfer_failed` carries
the operation ID, error code and current state. Preparation expires after
10 seconds, and stop and start each expire after 3 seconds. A timeout waiting
for stop never changes the owner. If a handoff was in progress at server
restart, the server advances the epoch and restores playback paused.

`play_here` still requests stop from an online owner before switching. When
the source socket is offline, taking over is explicit and the user interface
must say that the other device might still be playing offline. On reconnect
the old owner adopts the server state before sending reports or queue changes.
