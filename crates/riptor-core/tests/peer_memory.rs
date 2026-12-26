//! A torrent that runs for weeks must not keep every peer it ever met.

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use librqbit::limits::LimitsConfig;
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{
    create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session,
    SessionOptions, TorrentStateLive,
};
use librqbit_core::hash_id::Id20;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PIECE: u32 = 256 * 1024;
const BLOCK: u32 = 16 * 1024;

struct Running {
    session: Arc<Session>,
    live: Arc<TorrentStateLive>,
    hash: Id20,
    addr: SocketAddr,
}

/// One torrent running on loopback, finished or with nothing downloaded yet.
async fn run_torrent(tmp: &Path, finished: bool, upload_bps: Option<u32>) -> Running {
    let content = tmp.join("content");
    std::fs::create_dir_all(&content).unwrap();
    std::fs::write(content.join("a.bin"), vec![7u8; 4 * PIECE as usize]).unwrap();
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(PIECE),
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let folder = if finished { content } else { tmp.join("empty") };

    let session = Session::new_with_opts(
        tmp.to_path_buf(),
        SessionOptions {
            dht: None,
            persistence: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(created.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(folder.to_str().unwrap().into()),
                ratelimits: LimitsConfig {
                    upload_bps: upload_bps.and_then(NonZeroU32::new),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    for _ in 0..600 {
        if let Some(live) = handle.live() {
            assert_eq!(handle.stats().finished, finished);
            let port = session.listen_addr().unwrap().port();
            return Running {
                live,
                hash: created.info_hash(),
                addr: (Ipv4Addr::LOCALHOST, port).into(),
                session,
            };
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the torrent never started: {}", handle.stats());
}

fn known(live: &TorrentStateLive) -> usize {
    let s = live.stats_snapshot().peer_stats;
    (s.queued + s.connecting + s.live + s.dead + s.not_needed) as usize
}

async fn until(what: &str, live: &TorrentStateLive, done: impl Fn() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: {:?}", live.stats_snapshot().peer_stats);
}

/// A bare client that has shaken hands with us.
async fn connect(t: &Running) -> TcpStream {
    let mut s = TcpStream::connect(t.addr).await.unwrap();
    let mut hello = b"\x13BitTorrent protocol".to_vec();
    hello.extend_from_slice(&[0u8; 8]);
    hello.extend_from_slice(&t.hash.0);
    hello.extend_from_slice(&[9u8; 20]);
    s.write_all(&hello).await.unwrap();
    let mut answer = [0u8; 68];
    s.read_exact(&mut answer).await.unwrap();
    s
}

/// Ports nothing listens on.
async fn closed_ports(n: usize) -> Vec<SocketAddr> {
    let mut held = Vec::new();
    for _ in 0..n {
        held.push(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
    }
    held.iter().map(|l| l.local_addr().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_forgets_peers_it_is_done_with() {
    let tmp = tempfile::tempdir().unwrap();
    let t = run_torrent(tmp.path(), true, None).await;

    let peers = closed_ports(40).await;
    for p in &peers {
        assert!(t.live.add_peer(*p).unwrap());
    }
    until("peers were kept", &t.live, || known(&t.live) == 0).await;
    assert_eq!(t.live.stats_snapshot().peer_stats.seen, 40);
    for p in &peers {
        assert!(!t.live.add_peer(*p).unwrap(), "{p} would be dialled again");
    }

    for _ in 0..5 {
        let c = connect(&t).await;
        until("not connected", &t.live, || known(&t.live) == 1).await;
        drop(c);
        until("incoming kept", &t.live, || known(&t.live) == 0).await;
    }
    t.session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unfinished_torrent_forgets_incoming_peers_that_left() {
    let tmp = tempfile::tempdir().unwrap();
    let t = run_torrent(tmp.path(), false, None).await;
    for _ in 0..5 {
        let c = connect(&t).await;
        until("not connected", &t.live, || known(&t.live) == 1).await;
        drop(c);
        until("incoming kept", &t.live, || known(&t.live) == 0).await;
    }
    t.session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_of_made_up_peers_is_capped_and_gives_way() {
    let tmp = tempfile::tempdir().unwrap();
    let t = run_torrent(tmp.path(), false, None).await;
    let mut taken = 0;
    for i in 0..10_000u32 {
        let ip = Ipv4Addr::new(127, 1, (i >> 8) as u8, i as u8);
        taken += usize::from(t.live.add_peer((ip, 1).into()).unwrap());
    }
    // A little over is fine: peers changing state are briefly in neither count.
    assert!(taken >= 4000, "{taken} peers were taken");
    assert!(known(&t.live) <= 4300, "{} are kept", known(&t.live));

    // Once some have failed, a peer from the tracker still gets in.
    until("none failed", &t.live, || {
        t.live.stats_snapshot().peer_stats.dead > 100
    })
    .await;
    for real in closed_ports(20).await {
        assert!(t.live.add_peer(real).unwrap(), "{real} was kept out");
    }
    assert!(known(&t.live) <= 4300);
    t.session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_asking_for_too_much_at_once_is_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    // Slow enough that the requests queue up.
    let t = run_torrent(tmp.path(), true, Some(64 * 1024)).await;
    let mut c = connect(&t).await;
    let mut flood = Vec::new();
    for i in 0..5000u32 {
        flood.extend_from_slice(&13u32.to_be_bytes());
        flood.push(6);
        flood.extend_from_slice(&(i % 4).to_be_bytes());
        flood.extend_from_slice(&((i % (PIECE / BLOCK)) * BLOCK).to_be_bytes());
        flood.extend_from_slice(&BLOCK.to_be_bytes());
    }
    // Under the 10 s idle timeout, which would close it anyway.
    let closed = tokio::time::timeout(Duration::from_secs(6), async {
        let mut buf = vec![0u8; 64 * 1024];
        // Being cut off mid-write is the point.
        let _ = c.write_all(&flood).await;
        while matches!(c.read(&mut buf).await, Ok(n) if n > 0) {}
    })
    .await;
    assert!(closed.is_ok(), "the flood was queued");
    t.session.stop().await;
}
