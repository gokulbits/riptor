# Vendored dependencies

## librqbit 9.0.1

Copied unmodified from crates.io (`librqbit-9.0.1`), plus the patches below.
Every change is marked in the source with a `RIPTOR PATCH` comment. Re-apply them
when upgrading, and try to upstream each one.

The sibling crates that stay on crates.io (`librqbit-buffers`,
`librqbit-clone-to-owned`, `librqbit-sha1-wrapper`, `librqbit-upnp`) belong to the
same release as the fork, so keep them on 9.0.1 until the fork is rebased.

| File | Change | Why | Upstream |
| --- | --- | --- | --- |
| `src/session_persistence/json.rs` | Lift the "only FilesystemStorageFactory can be persisted" check. | Riptor installs `CachedStorageFactory` as the session's *default* factory, so restored torrents use it correctly. Without persistence there is no fast-resume, and every restart would re-hash every torrent. | Not yet: propose "allow when the factory is the session default". |
| `src/torrent_state/live/mod.rs` | `TorrentStateLive::ratelimits()` returns the torrent's own `Limits`. | Per-torrent speed limits that change at runtime. librqbit only set them from the add options; Riptor now applies each torrent's limits to its live limiter every tick. | Not yet; trivial to upstream. |
| `src/torrent_state/live/mod.rs`, `src/lib.rs` | Web-seed hooks on `TorrentStateLive`: `webseed_acquire` (reserve the next needed piece under a pseudo-peer handle, never stealing), `webseed_piece` (write a whole piece through the normal chunk path, hash-check it, flush it, then count and announce it), `webseed_release`, `webseed_done`; `TorrentStateLive` is re-exported. | librqbit has no BEP 19 web seeds. Riptor fetches pieces over HTTP (`riptor-core/src/webseed.rs`) and hands them over here, so they're verified and stored exactly like peer data. | Not yet; upstream would want a native web-seed peer type. |
| `src/torrent_state/live/mod.rs` | `TorrentStateLive::set_file_priority_levels` reorders the file list pieces are picked from. | Per-file High/Normal/Low priority. librqbit already downloads file by file in name order; this puts higher-priority files first. | Not yet; upstream has a TODO to make it configurable. |
| `src/torrent_state/mod.rs`, `src/session.rs`, `src/session_persistence/json.rs` | `ManagedTorrent::trackers()` / `set_trackers()`: a runtime tracker list used when the torrent next starts and saved with the session. | Editing a torrent's trackers without re-adding (and rechecking) it. | Not yet. |
| `src/riptor_pick.rs` (new), `src/piece_tracker.rs`, `src/chunk_tracker.rs`, `src/torrent_state/live/mod.rs`, `src/lib.rs` | Rarest-first piece order: `TorrentStateLive::set_rarest_first` and `refresh_availability` (a once-a-second count of how many live peers have each piece, taken outside the peer locks), `AcquireRequest::availability` / `salt`, `ChunkTracker::queued_by_file`, and `riptor_pick::pick_rarest` (fewest peers first, within the first file the peer can serve, ties broken by `salt`). Off, librqbit's own order stays: file by file, first and last piece of each file, then the rest from the start. | Per-torrent "Sequential" or "Rarest first". librqbit never counts availability and always picks in order. Tests: `riptor-core/tests/piece_pick.rs` and `loopback.rs`. | Not yet; upstream would want a piece-picker option. |
| `src/torrent_state/mod.rs` | `ManagedTorrent::have_pieces()` for live and paused torrents. | The piece map, and knowing how much of a file's start is on disk for play-while-downloading. | Not yet; trivial. |
| `src/torrent_state/live/mod.rs`, `src/session.rs` | `TorrentStateLive::add_peer` (public wrapper) and `drop_peers_where`; `Session::set_banned` / `is_banned`, checked next to the blocklist for incoming and outgoing peers. | Adding a peer by address and banning peers by hand. | Not yet. |
| `src/storage/mod.rs`, `src/torrent_state/initializing.rs` | `TorrentStorage::data_unchanged` (default false, forwarded by `Box`): fast resume skips its sample reads when the storage vouches for the files. | Riptor stamps each file's path, size and modified time, so starts and VPN reconnects don't read samples of every torrent. | Not yet. |
| `src/torrent_state/initializing.rs` | Fast resume treats a sampled piece with the wrong hash as broken. Upstream checked `is_err()` on a `Result<bool>`, so only read errors counted and damaged data was trusted. | Damaged files must lead to a full check. | Worth reporting. |
| `src/session.rs`, `src/torrent_state/mod.rs` | `Session::set_concurrent_init_limit` changes how many torrents check their files at once while running (idle slots are dropped at once, busy ones when their check finishes); `acquire_init_permit` / `release_init_permit`, `concurrent_init_limit`, `concurrent_init_available`. | The "Torrents to check at once" setting applies without restarting the session. | Not yet; upstream could make the limit a runtime option. |
| `src/session.rs` | `SessionOptions::blocklist_file`, loaded with the existing `IpRanges::load_from_file`. | Blocklists from a local file as well as a URL. | Not yet; trivial. |
| `src/session.rs` | New `SessionOptions::dns_resolver`, used for the HTTP(S) tracker client. | On the VPN, tracker hostnames are resolved through the tunnel (see `riptor-core/src/dns.rs`), not by the system resolver. | Not yet. |
| `src/session.rs` | The HTTP(S) tracker client is built with `no_proxy()` when no proxy is configured. | reqwest 0.13 reads the system proxy (the updater turns that feature on). A proxy on the machine would carry tracker requests out past the VPN binding. | Not yet; upstream may want it as an option. |
| `src/session.rs`, `src/peer_connection.rs` | An empty `client_name_and_version` sends no `User-Agent` to HTTP(S) trackers and no `v` in the extended handshake. | Anonymous mode names no client. Riptor sets its own peer ID and name (`riptor-core/src/identity.rs`); librqbit's default is `-rQ9010-` and "rqbit 9.0.1". Tests: `riptor-core/tests/identity.rs`. | Not yet; trivial. |
| `src/session.rs` | New `SessionOptions::bind_local_ip`, applied as reqwest's `local_address` for HTTP(S) trackers. | reqwest can't bind to an interface on Windows. Pinning the source address to the VPN adapter's IP keeps tracker requests inside the tunnel, and makes them fail rather than leak if it drops. | Not yet. |
| `src/mse.rs` (new), `src/peer_connection.rs`, `src/session.rs`, `src/stream_connect.rs`, `src/lib.rs`, `Cargo.toml` | MSE/PE peer encryption: the handshake for both sides, RC4 reader/writer wrappers, `ConnectionOptions::encryption` (`EncryptionPolicy`: disabled, prefer, require), outgoing in `manage_peer_outgoing` with a plain reconnect under prefer and a bounded plain-only memory, incoming in `check_incoming_connection`. Adds `num-bigint` and `rc4`. | librqbit has no protocol encryption; some networks throttle plain BitTorrent and some peers require it. | Not yet; would need upstream's design for the option. |
| `src/read_buf.rs` | `read_handshake` keeps reading, under one deadline, until the whole 68-byte handshake is in. | It assumed one read returns all of it, which encrypted streams (and slow links) don't guarantee. | Not yet; a plain robustness fix. |
| `src/riptor_observe.rs`, `src/peer_connection.rs`, `src/lib.rs` | A process-wide observer told each peer's `yourip` from its extended handshake (BEP 10). | Riptor's swarm leak check compares the address peers see with the VPN's (`riptor-core/src/seen_ip.rs`). | Not yet; upstream might prefer it in per-peer stats. |
| `src/session.rs` | `checked_validate` bounds `piece length` (non-zero, at most 256 MiB) at both places metadata is validated: the torrent-file path and the BEP 9 path. | `librqbit_core::lengths::Lengths::new` guards `total_length` but divides by `piece_length` without checking it, so metadata claiming 0 aborts the process. Peers send metadata too, so it can't be checked only on the way in; `riptor_core::input::check_metadata` is the earlier, friendlier check for bytes Riptor holds. `librqbit-core` is not vendored, so this is the lowest layer Riptor can reach. | Worth reporting: the fix belongs in `Lengths::new`. |
| `src/torrent_state/live/peers/mod.rs`, `live/mod.rs` | A peer the torrent is done with loses its record; only its address is kept (`SettledPeers`, the last 8192), so it isn't dialled again. An incoming peer that left is forgotten. Past 4096 records a new peer takes the place of one that failed, or is refused if none has. | Records were never removed, so a finished torrent kept every peer it ever tried: memory grew for as long as it seeded. A peer sending made-up peer lists could grow it at will. Tests: `riptor-core/tests/peer_memory.rs`. | Not yet; a plain leak fix. |
| `src/torrent_state/live/mod.rs` | A peer with more than 2048 requested blocks waiting is disconnected (`MAX_QUEUED_UPLOADS`). | The upload queue had no limit, so under an upload limit one peer could fill our memory with requests. Test: `riptor-core/tests/peer_memory.rs`. | Not yet. |
| `src/storage/mod.rs`, `src/torrent_state/initializing.rs`, `src/torrent_state/mod.rs` | `TorrentStorage::file_exists`: when the saved progress says a torrent is finished and a selected file is gone, the check ends in a `FilesMissing` error and keeps the progress. `ManagedTorrent::files_missing` reports it and `check_again` looks again, paused. | A missing file read as "not downloaded yet": the progress was thrown away, blank files were made and everything downloaded again, for instance when a drive wasn't mounted. Tests: `riptor-core/tests/loopback.rs`. | Not yet. |
| `src/session.rs` | Restored torrents always start paused. | They went live straight after their check, before Riptor had seen the result or applied its holds. | No: Riptor's scheduler starts them. |

### Security findings to report upstream

* **Divide by zero on `piece length` 0:** `librqbit_core::lengths::Lengths::new`
  checks `total_length` but not `piece_length`, so a `.torrent` — or metadata a
  peer sends over BEP 9 — claiming `piece length 0` panics, and with
  `panic = "abort"` takes the process with it. Patched in `session.rs` above;
  the real fix is a guard in `Lengths::new`. Report privately with the bencode
  crashes and the path escape.
* **Windows path escape:** `FileIteratorName::to_pathbuf()` builds paths with `PathBuf::push`. A torrent path component with a drive prefix (for example `C:x`) *replaces* the whole path on Windows, so `FilesystemStorage` can write outside the output folder. Riptor is not affected: `riptor-storage` rebuilds every path from the raw components (`crates/riptor-storage/src/sanitize.rs`). Report this privately to the maintainer before it is mentioned publicly.
* `Session::delete` with `delete_files` calls `remove_directory_if_empty("")` on the torrent's output folder whenever that folder isn't the session default. That can remove a user-chosen, empty save folder. Riptor's storage only removes folders it created.

## librqbit-tracker-comms 9.0.1 and librqbit-dht 9.0.1

Copied from crates.io and wired in via `[patch.crates-io]`.

| File | Change | Why | Upstream |
| --- | --- | --- | --- |
| `src/resolve_hook.rs` (both), `src/lib.rs` | An optional process-wide resolver (`set_resolver`). Unset, lookups use `tokio::net::lookup_host` as before. | Riptor installs its tunnel resolver while the VPN is up, so UDP tracker hostnames and DHT bootstrap hosts are looked up through the tunnel instead of the system DNS. | Not yet; a resolver option on the session would be cleaner upstream. |
| `tracker-comms/src/tracker_comms.rs`, `dht/src/dht.rs` | The two `lookup_host` calls go through `resolve_hook::lookup`. | Same. | Same. |
| `dht/src/dht.rs`, `dht/src/persistence.rs`, `dht/src/lib.rs` | Node ids are random (`random_node_id`) instead of `-rQ9010-` plus random bytes, and a saved `dht.json` whose id has that shape (`names_a_client`) is loaded without its table and peer store, so a new id is made. | Every DHT query carries the node id, so the prefix named the client and its version to thousands of nodes. A tagged id also sits in a narrow corner of the keyspace. Test: `riptor-core/tests/identity.rs`. | Not yet; BEP 42 ids would be better upstream. |
| `dht/src/dht.rs`, `dht/src/persistence.rs` | `DhtConfig::remembered_port`: when the port came from the saved `dht.json` and can't be bound, bind a random one instead of failing. | The saved port is random the first time. Windows reserves UDP ranges that change between boots (and other programs can hold a port), and the failed bind stopped the whole session: "Riptor could not start", os error 10013. A port the user chose still fails loudly. Test: `riptor-core/tests/dht_port.rs`. | Not yet; a plain robustness fix. |
| `tracker-comms/src/observe.rs`, `tracker_comms.rs`, `tracker_comms_http.rs`, `lib.rs` | A process-wide observer told about every announce: host, success, seeders and leechers (HTTP and UDP), and the BEP 24 `external ip`. HTTP `complete`/`incomplete` became optional so "not sent" isn't read as zero. | Seeding where the swarm needs it, the swarm leak check and the connections ledger. | Not yet; a per-torrent stats channel would be cleaner upstream. |
| `dht/src/dht.rs` | At most 256 lookups wait at once per torrent (`MAX_PENDING_LOOKUPS`); the next round asks again. | All lookups share one rate limiter, so with a few hundred running torrents they were added faster than they were sent. No test. | Not yet. |

## librqbit-lsd 9.0.1

Copied from crates.io (without its example) and wired in via `[patch.crates-io]`.

| File | Change | Why | Upstream |
| --- | --- | --- | --- |
| `src/lib.rs` | The announce task ends when the torrent drops its peer stream. | Every start of a torrent left another task running until the session ended, still announcing torrents that had been stopped. No test: it needs multicast sockets, which would raise a firewall prompt. | Not yet; a plain leak fix. |

## librqbit-bencode 9.0.1

Copied from crates.io and wired in via `[patch.crates-io]`. Found by `crates/riptor-core/tests/hostile_input.rs`.

| File | Change | Why | Upstream |
| --- | --- | --- | --- |
| `src/deserialize.rs` | Lists and dicts nest at most 64 deep (`Error::TooDeep`). | Deserializing recurses per level. About 40 KB of `llll...` in a `.torrent`, or in a peer's extended message, overflowed the stack and aborted the process. | Not yet; report privately first. |
| `src/deserialize.rs` | Integers and string lengths use atoi's checked parsers. | Long digit strings panicked in debug builds and wrapped silently in release. | Not yet. |

## librqbit-dualstack-sockets 0.7.0

Copied from crates.io and wired in via `[patch.crates-io]`, with the patch below. It is the
basis of Riptor's app-only VPN: only Riptor's sockets are pinned to the tunnel adapter, so
the rest of the system keeps its normal connection.

| File | Change | Why | Upstream |
| --- | --- | --- | --- |
| `src/bind_device.rs`, `Cargo.toml` | Windows `BindDevice`: resolve the adapter by friendly name or `#index` (via `network-interface`), and pin sockets with `IP_UNICAST_IF` / `IPV6_UNICAST_IF` (`windows-sys`). | `bind_device_name` was Linux/macOS only. On Windows it errored, so torrent traffic couldn't be tied to the VPN adapter. Pinned sockets fail instead of leaking if the adapter disappears. Tested in `crates/riptor-core/tests/bind_device.rs`. | Not yet; a good upstream candidate. |
