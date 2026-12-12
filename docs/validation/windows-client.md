# Windows connection checkpoint

Verified on the current Windows development host, 2026-11-19:

- `cargo test --workspace`: 32 passing tests. Two top-level tests are opt-in:
  the 100,000-track measurement (run separately at S4) and the subprocess helper
  (invoked by the passing single-instance test).
- `cargo clippy --workspace --all-targets --features dagaz-windows/ui -- -D warnings`:
  passed, including the native UI target.
- `cargo fmt --all -- --check` and `git diff --check`: passed.
- `cargo build --release -p dagaz-windows --features ui`: passed.
- Native release window: launch/close, agreed green primary action, resize to
  minimum 760×580 client size, complete two-line validation error, entered address
  preserved. Previous native checks also cover Cyrillic input and Tab focus.
- Real server HTTP/SQLite/RustFS integration: pair, encrypted save and replacement,
  restore, authenticated request and revocation. Client-only tests also cover
  reused/incorrect pairing codes, tampered encrypted data, origin rejection,
  redirect refusal and a second process attempting the same profile.
- Fresh independent code review of W1 and S4 found no Important/Critical issue.

Visual check found that direct theme-field mutation left GPUI render tokens
unchanged: the primary button stayed white. Using `Theme::update` synchronizes
colors, tokens and the base theme. Native release rerun confirmed the green
button after this correction; no new visual snapshot framework was introduced.

Not yet verified: Windows 10, alternate DPI/text scaling, mutex behavior across
separate Windows logon sessions, live public HTTPS, power loss during filesystem
replacement, or the final whole-product acceptance checks. The release binary
at W1 provided connection setup only.

## W2 catalog and streaming

The Windows client pairs with the real Rust/SQLite/RustFS fixture, uploads WAV,
MP3 and FLAC, finds the imported tracks through search, and receives the expected
bytes from each pinned revision. The loopback transport tests additionally cover
Cyrillic and cursor forwarding, effective quality and HTTP 425, rejection of a
wrong Content-Range, a seek into a different block, and cancellation during
an outage. The decoder test starts a 90-second WAV before receiving its entire
body and seeks in all three formats.

The opt-in test with a Windows audio endpoint verifies user pause through a
simulated outage and seek, separately requested bytes for the next track, and
play/stop on the native output. A process smoke test with its own profile
created and closed the GPUI window. Manual system media key and connected-window
interaction coverage remains for the release checks.

Streaming requests aligned blocks of up to 512 KiB. Only the current block, one
sequential block and the first block of the next track are kept ahead of the
decoder. Window or application restart does not persist the upload draft,
playback queue or shuffle seed in W2. W3 covers durable local storage.

## W5 library editing

The Windows client tests cover folder selection with duplicate names, omitted
and cleared fields, and a lost upload response after the server accepted a
chunk. The repeat sends the same creation key and starts at the confirmed offset.
The live RustFS test applies an artwork and clears tags on two tracks while a
third conflicts. It checks that the stale change leaves the newer tag intact.
It also verifies rejection of invalid artwork and stale deletions, plus
playlist create, rename, delete and 105 ordered occurrences across two pages.

Catalog rows are virtualized and cover images load asynchronously. Manual
keyboard navigation, Explorer drag-and-drop and visual inspection of the
connected editor remain to be checked on the actual window.

## W3 offline library

The Windows client stores the catalog, sync cursor, completed selections and
partial transfers in a SQLite database scoped to the paired server address.
Offline search uses the saved media and cached thumbnails. A separate disk
cache evicts streamed ranges at 1 GiB and removes matching ranges when a
download completes.

The RustFS fixture covers an interrupted download resumed after reopening the
store, shared copies across a track, playlist and album, and refresh after a
tag edit at a lower selection quality. It verifies that removing a selection
preserves other references. Deleting a track on the server removes its partial
file. Refreshing the playlist removes the deleted track from the snapshot. Its
completed file and thumbnail remain available after server shutdown until the
user removes the local copy. The local storage test covers a
corrupted replacement and a failed file rename, with the old copy still
readable in both cases. The native audio test also plays the saved MP3 from
a local file after shutting down its loopback server.

The cold-start fixture exercises the persisted store with the server stopped.
The full offline window interaction, a physically full disk, and the 1 GiB
cache under sustained playback remain for release verification.

## W4 playback handoff

The Windows reconnect test checks that reports wait for the first authoritative
state, a newer owner rejects local playback, and a repeated start operation
is ignored. The native audio test verifies that preparing a track at a
nonzero position leaves it paused and that the audio worker returns the
position after stopping.

The RustFS fixture launches two Dagaz Windows processes with temporary profiles.
It transfers a playing MP3 in both directions. Each transfer checks progress
from the new owner, the position and the shuffled occurrence of a duplicate
track. The test scripts use the HTTP control endpoint to issue transfer commands.
The physical Windows–Android handoff and manual device-selection UI checks
remain for client and release validation.
