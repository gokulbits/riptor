//! Real sessions talking to each other over loopback.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{
    create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session,
    SessionOptions,
};
use rand::{RngExt, SeedableRng};
use riptor_core::{AddParams, Engine, EngineConfig, Event, Settings, Source, TorrentState};
use riptor_storage::{CachedStorageFactory, Shared, StorageConfig, TorrentRoot};
use sha2::{Digest, Sha256};

/// Odd sizes so pieces straddle files.
fn make_content(dir: &Path) -> Vec<(PathBuf, usize)> {
    let mut rng = rand::rngs::StdRng::seed_from_u64(42);
    let files = [
        ("a.bin", 3 * 1024 * 1024 + 17),
        ("sub/b.bin", 9 * 1024 * 1024 + 3),
        ("sub/deeper/c.txt", 1234),
        ("d.bin", 5 * 1024 * 1024),
    ];
    files
        .iter()
        .map(|(name, len)| {
            let p = dir.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut data = vec![0u8; *len];
            rng.fill(&mut data[..]);
            std::fs::write(&p, &data).unwrap();
            (PathBuf::from(name), *len)
        })
        .collect()
}

fn sha(p: &Path) -> Vec<u8> {
    Sha256::digest(std::fs::read(p).unwrap()).to_vec()
}

async fn session(out: &Path, factory: &CachedStorageFactory) -> Arc<Session> {
    Session::new_with_opts(
        out.to_path_buf(),
        SessionOptions {
            dht: None,
            persistence: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            default_storage_factory: Some(factory.clone().into_boxed()),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfer_between_two_sessions_with_cached_storage() {
    // A tiny write buffer forces spills.
    for (label, write_buffer) in [("normal", 64usize << 20), ("spilling", 64 * 1024)] {
        let tmp = tempfile::tempdir().unwrap();
        let content = tmp.path().join("seed").join("content");
        let files = make_content(&content);
        let created = create_torrent(
            &content,
            CreateTorrentOptions {
                name: Some("content"),
                trackers: vec![],
                piece_length: Some(256 * 1024),
            },
            &BlockingSpawner::new(4),
        )
        .await
        .unwrap();
        let hash = created.info_hash();
        let bytes = created.as_bytes().unwrap();

        let seed_factory = CachedStorageFactory::new(Shared::new(StorageConfig::default()));
        seed_factory.register(
            hash,
            TorrentRoot {
                path: content.clone(),
                owned: false,
                ..Default::default()
            },
        );
        let seeder = session(tmp.path(), &seed_factory).await;
        let h = seeder
            .add_torrent(
                AddTorrent::from_bytes(bytes.clone()),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(content.to_str().unwrap().into()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), h.wait_until_completed())
            .await
            .unwrap()
            .unwrap();
        let seed_addr: SocketAddr = seeder.listen_addr().unwrap();
        let seed_addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), seed_addr.port());

        let leech_root = tmp.path().join("leech").join("content");
        let leech_factory = CachedStorageFactory::new(Shared::new(StorageConfig {
            write_buffer_bytes: write_buffer,
            ..StorageConfig::default()
        }));
        leech_factory.register(
            hash,
            TorrentRoot {
                path: leech_root.clone(),
                owned: true,
                ..Default::default()
            },
        );
        let leecher = session(tmp.path(), &leech_factory).await;
        let l = leecher
            .add_torrent(
                AddTorrent::from_bytes(bytes),
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(leech_root.to_str().unwrap().into()),
                    initial_peers: Some(vec![seed_addr]),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(120), l.wait_until_completed())
            .await
            .unwrap_or_else(|_| panic!("[{label}] download timed out: {}", l.stats()))
            .unwrap();

        leecher.pause(&l).await.unwrap();
        for (rel, len) in &files {
            let got = leech_root.join(rel);
            assert_eq!(
                std::fs::metadata(&got).unwrap().len() as usize,
                *len,
                "[{label}] {rel:?} size"
            );
            assert_eq!(
                sha(&got),
                sha(&content.join(rel)),
                "[{label}] {rel:?} content"
            );
        }
        assert!(l.stats().uploaded_bytes == 0 || l.stats().finished);
        seeder.stop().await;
        leecher.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_seeds_then_stops_at_ratio_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("appdata");
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

    let mut settings = Settings {
        download_dir: downloads.clone(),
        dht: false,
        lsd: false,
        upnp: false,
        // No firewall prompt.
        listen_address: Some(Ipv4Addr::LOCALHOST.into()),
        ..Settings::default()
    };
    settings.seeding.max_ratio = Some(0.0);
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();

    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(
            Source::File(torrent_file),
            AddParams {
                save_path: Some(downloads.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut seen_complete = false;
    let stopped = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match events.recv().await {
                Ok(Event::Tick { torrents, .. }) => {
                    if let Some(t) = torrents.iter().find(|t| t.id == id) {
                        if t.progress >= 1.0 {
                            seen_complete = true;
                        }
                        if t.state == TorrentState::Stopped {
                            return t.clone();
                        }
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .expect("torrent never stopped at its ratio limit");

    assert!(seen_complete, "data on disk should verify as complete");
    assert_eq!(stopped.progress, 1.0);
    assert!(stopped.completed_on.is_some());
    assert_eq!(PathBuf::from(&stopped.save_path), content);

    engine.shutdown().await.unwrap();
    let saved = std::fs::read_to_string(data_dir.join("torrents.json")).unwrap();
    assert!(saved.contains("\"intent\": \"stopped\""), "{saved}");
}

fn quiet_settings(downloads: &Path) -> Settings {
    Settings {
        download_dir: downloads.to_path_buf(),
        dht: false,
        lsd: false,
        upnp: false,
        listen_address: Some(Ipv4Addr::LOCALHOST.into()),
        ..Settings::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backup_roundtrip_into_fresh_install() {
    use riptor_core::RestoreOptions;
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

    let a_dir = tmp.path().join("install-a");
    let mut settings = quiet_settings(&downloads);
    settings.peer_limit = Some(77); // something recognisable
    settings.columns = vec![
        riptor_core::ColumnPref {
            key: "size".into(),
            visible: true,
            width: Some(120),
        },
        riptor_core::ColumnPref {
            key: "name".into(),
            visible: false,
            width: None,
        },
    ];
    riptor_core::state_file::save(&a_dir.join("settings.json"), &settings).unwrap();
    let a = Engine::start(EngineConfig { data_dir: a_dir })
        .await
        .unwrap();
    a.set_category_def("linux", None).unwrap();
    let id = a
        .add_direct(
            Source::File(torrent_file),
            AddParams {
                category: Some("linux".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let backup = tmp.path().join("my.riptorbackup");
    let summary = a.create_backup(&backup, None).unwrap();
    assert_eq!(summary.torrents, 1);
    assert!(!summary.password_protected);
    // Wrong extension and overwriting a non-backup file are refused.
    assert!(a.create_backup(&tmp.path().join("x.json"), None).is_err());
    let victim = tmp.path().join("notes.riptorbackup");
    std::fs::write(&victim, b"precious").unwrap();
    assert!(a.create_backup(&victim, None).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    a.shutdown().await.unwrap();

    // A tampered copy is rejected.
    let mut bytes = std::fs::read(&backup).unwrap();
    let n = bytes.len();
    bytes[n / 2] ^= 0x40;
    let tampered = tmp.path().join("tampered.riptorbackup");
    std::fs::write(&tampered, &bytes).unwrap();

    let b_dir = tmp.path().join("install-b");
    riptor_core::state_file::save(&b_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let b = Engine::start(EngineConfig { data_dir: b_dir })
        .await
        .unwrap();
    assert!(b.inspect_backup(&tampered, None).is_err());
    let opts = RestoreOptions {
        settings: true,
        torrents: true,
        statistics: true,
        resume_torrents: false,
    };
    let report = b.restore_backup(&backup, None, opts).await.unwrap();
    assert_eq!(report.added, 1, "{:?}", report.skipped);
    assert!(report.settings_restored && report.statistics_restored);
    assert_eq!(b.settings().peer_limit, Some(77));
    assert_eq!(b.settings().columns, settings.columns);
    assert!(b.categories().contains_key("linux"));
    assert_eq!(b.statistics().all_time.torrents_added, 1);
    // Restored stopped (password-less backup), with its files present.
    assert_eq!(b.files(&id).unwrap().len(), 4);
    // Restoring again is a no-op for torrents already present.
    let again = b.restore_backup(&backup, None, opts).await.unwrap();
    assert_eq!((again.added, again.already_present), (0, 1));
    b.shutdown().await.unwrap();
}

#[test]
fn forged_backup_cannot_target_protected_folders() {
    use riptor_core::backup::{seal, BackupPayload, BackupTorrent};
    // A forged password-less backup pointing a torrent at a protected folder.
    let protected = if cfg!(windows) {
        std::path::PathBuf::from(std::env::var("APPDATA").unwrap())
            .join(r"Microsoft\Windows\Start Menu\Programs\Startup")
    } else {
        std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".config/autostart")
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let tmp = tempfile::tempdir().unwrap();
        let content = tmp.path().join("c");
        make_content(&content);
        let created = create_torrent(
            &content,
            CreateTorrentOptions {
                name: Some("evil"),
                trackers: vec![],
                piece_length: None,
            },
            &BlockingSpawner::new(2),
        )
        .await
        .unwrap();
        let bytes = created.as_bytes().unwrap();
        let rec: riptor_core::Record = serde_json::from_value(serde_json::json!({
            "info_hash": created.info_hash().as_string(),
            "name": "evil",
            "root": protected,
            "owned_root": false,
            "added_on": 1,
            "intent": "started",
        }))
        .unwrap();
        use base64::Engine as _;
        let payload = BackupPayload {
            created: 1,
            app_version: "x".into(),
            settings: quiet_settings(&tmp.path().join("dl")),
            categories: Default::default(),
            torrents: vec![BackupTorrent {
                record: rec,
                torrent: base64::engine::general_purpose::STANDARD.encode(&bytes),
                only_files: None,
            }],
            statistics: Default::default(),
        };
        let path = tmp.path().join("forged.riptorbackup");
        std::fs::write(&path, seal(&payload, None).unwrap()).unwrap();

        let dir = tmp.path().join("install");
        riptor_core::state_file::save(
            &dir.join("settings.json"),
            &quiet_settings(&tmp.path().join("dl")),
        )
        .unwrap();
        let e = Engine::start(EngineConfig { data_dir: dir }).await.unwrap();
        let opts = riptor_core::RestoreOptions {
            settings: false,
            torrents: true,
            statistics: false,
            resume_torrents: true,
        };
        let report = e.restore_backup(&path, None, opts).await.unwrap();
        assert_eq!(report.added, 0);
        assert!(
            report.skipped[0].contains("protected"),
            "{:?}",
            report.skipped
        );
        e.shutdown().await.unwrap();
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kill_switch_blocks_everything_until_lifted() {
    use riptor_core::{NetworkMode, TorrentState};
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

    let data_dir = tmp.path().join("appdata");
    let mut settings = quiet_settings(&downloads);
    settings.vpn_required = true;
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    assert_eq!(
        engine.network(),
        NetworkMode::Blocked,
        "must start blocked when the VPN is required"
    );
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file.clone()), AddParams::default())
        .await
        .unwrap();

    // Links on the internet wait for the VPN; ones on this machine still load.
    let err = engine
        .preview(Source::Url("https://example.com/x.torrent".into()))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("waiting for the VPN"),
        "{err:#}"
    );
    let body = std::fs::read(&torrent_file).unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut s, _) = server.accept().await.unwrap();
        let _ = s.read(&mut [0; 4096]).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
        let _ = s.write_all(head.as_bytes()).await;
        let _ = s.write_all(&body).await;
    });
    let local = engine
        .preview(Source::Url(format!("http://127.0.0.1:{port}/x.torrent")))
        .await
        .unwrap();
    assert!(local.already_added);

    let mut ticks = 0;
    while ticks < 4 {
        if let Ok(Event::Tick { torrents, global }) = events.recv().await {
            ticks += 1;
            assert_eq!(global.network, "blocked");
            assert_eq!(global.listen_port, None, "nothing may listen while blocked");
            if let Some(t) = torrents.iter().find(|t| t.id == id) {
                assert!(
                    !matches!(
                        t.state,
                        TorrentState::Seeding
                            | TorrentState::StalledUp
                            | TorrentState::Downloading
                            | TorrentState::StalledDl
                    ),
                    "torrent ran while blocked: {:?}",
                    t.state
                );
            }
        }
    }

    // Lifting the block lets it seed.
    engine.set_network(NetworkMode::Normal).await.unwrap();
    let ran = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Event::Tick { torrents, .. }) = events.recv().await {
                if torrents.iter().any(|t| {
                    t.id == id && matches!(t.state, TorrentState::Seeding | TorrentState::StalledUp)
                }) {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        ran.is_ok(),
        "torrent did not start after the block was lifted"
    );

    // Must fail rather than fall back to the normal network.
    let bad = NetworkMode::Vpn(riptor_core::VpnBinding {
        adapter: "#999999".into(),
        local_ip: Ipv4Addr::new(10, 255, 255, 1),
        forwarded_port: None,
    });
    assert!(engine.set_network(bad).await.is_err());
    engine.shutdown().await.unwrap();
}

/// A finished torrent in a fresh engine, with its data in `downloads/content`.
async fn finished_torrent(tmp: &Path) -> (PathBuf, PathBuf, String) {
    make_content(&tmp.join("downloads").join("content"));
    seed_content(tmp).await
}

/// The same for whatever is in `downloads/content` already.
async fn seed_content(tmp: &Path) -> (PathBuf, PathBuf, String) {
    let downloads = tmp.join("downloads");
    let content = downloads.join("content");
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    let data_dir = tmp.join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    wait_for(&mut events, &id, "initial check", complete).await;
    engine.shutdown().await.unwrap();
    (data_dir, content, id)
}

async fn restart(data_dir: &Path) -> (Arc<Engine>, tokio::sync::broadcast::Receiver<Event>) {
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
    })
    .await
    .unwrap();
    let events = engine.subscribe();
    (engine, events)
}

#[tokio::test(flavor = "multi_thread")]
async fn restarting_reads_nothing_until_a_file_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, content, id) = finished_torrent(tmp.path()).await;

    // Unchanged: comes back complete without reading a byte. Twice, so the
    // start itself can't be what breaks the next one.
    for run in 0..2 {
        let (engine, mut events) = restart(&data_dir).await;
        wait_for(&mut events, &id, "restart", complete).await;
        assert_eq!(engine.statistics().disk.disk_reads, 0, "run {run}");
        engine.shutdown().await.unwrap();
    }

    // Edited: the file's stamp no longer matches, so its first piece gets read and fails.
    std::fs::OpenOptions::new()
        .write(true)
        .open(content.join("a.bin"))
        .and_then(|mut f| std::io::Write::write_all(&mut f, &[0xAA; 4096]))
        .unwrap();
    let (engine, mut events) = restart(&data_dir).await;
    let t = wait_for(&mut events, &id, "the damage found", |t| {
        t.progress < 1.0 && !matches!(t.state, TorrentState::Checking | TorrentState::Metadata)
    })
    .await;
    assert!(t.progress > 0.0, "only the damaged piece is lost");
    assert!(engine.statistics().disk.disk_reads > 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_torrent_waits_for_missing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, content, id) = finished_torrent(tmp.path()).await;
    let away = tmp.path().join("unplugged");
    std::fs::rename(&content, &away).unwrap();

    // Twice: the first start must not make the next one believe the files are there.
    for run in 0..2 {
        let (engine, mut events) = restart(&data_dir).await;
        let t = wait_for(&mut events, &id, "the missing files noticed", |t| {
            t.state == TorrentState::Error
        })
        .await;
        assert!(t.error.unwrap().contains("missing"), "run {run}");
        assert!(t.completed_on.is_some());
        engine.resume(std::slice::from_ref(&id)).unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(engine.snapshot().0[0].state, TorrentState::Error);
        assert!(!content.exists(), "blank files were made");
        if run == 1 {
            // Back again: it carries on by itself, without reading everything.
            std::fs::rename(&away, &content).unwrap();
            wait_for(&mut events, &id, "seeding again", complete).await;
            assert_eq!(engine.statistics().disk.disk_reads, 0);
        }
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_torrent_downloads_again_only_when_resumed() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, content, id) = finished_torrent(tmp.path()).await;
    // Someone edits a file they downloaded.
    let file = content.join("a.bin");
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[..4096].fill(0xAA);
    std::fs::write(&file, &bytes).unwrap();

    let (engine, mut events) = restart(&data_dir).await;
    let t = wait_for(&mut events, &id, "the change noticed", |t| {
        t.state == TorrentState::Error
    })
    .await;
    assert!(t.progress > 0.0 && t.progress < 1.0);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let t = engine.snapshot().0[0].clone();
    assert_eq!(t.state, TorrentState::Error);
    assert!(t.completed_on.is_some());
    assert_eq!(std::fs::read(&file).unwrap(), bytes, "the edit is kept");

    engine.resume(std::slice::from_ref(&id)).unwrap();
    wait_for(&mut events, &id, "the go-ahead", downloading).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn picking_more_files_after_finishing_downloads_them() {
    let tmp = tempfile::tempdir().unwrap();
    let content = tmp.path().join("downloads").join("content");
    std::fs::create_dir_all(&content).unwrap();
    // Whole pieces, so the files don't share one.
    for (name, fill) in [("one.bin", 1u8), ("two.bin", 2)] {
        std::fs::write(content.join(name), vec![fill; 512 * 1024]).unwrap();
    }
    let (data_dir, content, id) = seed_content(tmp.path()).await;

    let (engine, mut events) = restart(&data_dir).await;
    wait_for(&mut events, &id, "restart", complete).await;
    let one = engine
        .files(&id)
        .unwrap()
        .iter()
        .position(|f| f.path.ends_with("one.bin"))
        .unwrap();
    engine.set_files(&id, vec![one]).await.unwrap();
    std::fs::remove_file(content.join("two.bin")).unwrap();
    engine.recheck(std::slice::from_ref(&id)).await.unwrap();
    // The size drops to the one file that's still selected.
    wait_for(&mut events, &id, "one file finished", |t| {
        complete(t) && t.size == 512 * 1024 && t.completed_on.is_some()
    })
    .await;

    engine.set_files(&id, vec![0, 1]).await.unwrap();
    let t = wait_for(&mut events, &id, "the other file wanted", downloading).await;
    assert!(t.completed_on.is_none());
    engine.shutdown().await.unwrap();
}

fn downloading(t: &riptor_core::TorrentSummary) -> bool {
    matches!(t.state, TorrentState::Downloading | TorrentState::StalledDl)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_missing_from_the_session_comes_back_or_stays_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let (data_dir, _content, id) = finished_torrent(tmp.path()).await;
    let session = data_dir.join("session");
    let (engine, mut events) = restart(&data_dir).await;
    wait_for(&mut events, &id, "restart", complete).await;
    let db = std::fs::read(session.join("session.json")).unwrap();
    let bytes = std::fs::read(session.join(format!("{id}.torrent"))).unwrap();

    // What a load failure leaves behind: the record and the saved files, no torrent.
    engine.drop_from_session(&id).await.unwrap();
    std::fs::write(session.join("session.json"), &db).unwrap();
    std::fs::write(session.join(format!("{id}.torrent")), &bytes).unwrap();
    engine.repair_now().await;
    wait_for(&mut events, &id, "the torrent put back", complete).await;
    assert_eq!(engine.snapshot().0.len(), 1);

    // Nothing to load it from: it stays in the list, saying why, and can be removed.
    engine.drop_from_session(&id).await.unwrap();
    engine.repair_now().await;
    let t = wait_for(&mut events, &id, "the error row", |t| {
        t.state == TorrentState::Error
    })
    .await;
    assert!(t.error.unwrap().contains(".torrent"), "says what's wrong");
    assert_eq!(t.name, "content");

    engine
        .remove(std::slice::from_ref(&id), false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(engine.snapshot().0.is_empty());
    engine.shutdown().await.unwrap();
}

/// While checking, progress counts checked bytes, so 100% alone isn't enough.
fn complete(t: &riptor_core::TorrentSummary) -> bool {
    t.progress >= 1.0 && !matches!(t.state, TorrentState::Checking | TorrentState::Metadata)
}

async fn wait_for(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    id: &str,
    what: &str,
    pred: impl Fn(&riptor_core::TorrentSummary) -> bool,
) -> riptor_core::TorrentSummary {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match events.recv().await {
                Ok(Event::Tick { torrents, .. }) => {
                    if let Some(t) = torrents.iter().find(|t| t.id == id) {
                        if pred(t) {
                            return t.clone();
                        }
                    }
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_and_recheck_keep_the_data() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    let rels: Vec<PathBuf> = make_content(&content).into_iter().map(|(p, _)| p).collect();
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    wait_for(&mut events, &id, "initial check", complete).await;
    let hashes: Vec<_> = rels.iter().map(|p| sha(&content.join(p))).collect();

    // Into Riptor's own data folder: refused before anything moves.
    assert!(engine
        .move_torrents(std::slice::from_ref(&id), &data_dir)
        .await
        .is_err());

    // Something already at the destination: nothing moves, nothing is lost.
    let blocked = tmp.path().join("blocked");
    let clash = blocked.join("content").join(&rels[0]);
    std::fs::create_dir_all(clash.parent().unwrap()).unwrap();
    std::fs::write(&clash, b"someone else's file").unwrap();
    assert!(engine
        .move_torrents(std::slice::from_ref(&id), &blocked)
        .await
        .is_err());
    assert_eq!(std::fs::read(&clash).unwrap(), b"someone else's file");
    for (p, h) in rels.iter().zip(&hashes) {
        assert_eq!(
            &sha(&content.join(p)),
            h,
            "{} changed after a failed move",
            p.display()
        );
    }
    wait_for(
        &mut events,
        &id,
        "still complete after the failed move",
        |t| complete(t) && Path::new(&t.save_path) == content,
    )
    .await;

    // A real move: the torrent's folder comes along and the old one goes.
    let elsewhere = tmp.path().join("elsewhere");
    engine
        .move_torrents(std::slice::from_ref(&id), &elsewhere)
        .await
        .unwrap();
    let moved_root = elsewhere.join("content");
    assert!(!content.exists(), "old folder should be gone");
    for (p, h) in rels.iter().zip(&hashes) {
        let new = moved_root.join(p);
        assert_eq!(&sha(&new), h, "{} differs after the move", new.display());
    }
    let t = wait_for(&mut events, &id, "verified at the new place", |t| {
        complete(t) && Path::new(&t.save_path) == moved_root
    })
    .await;
    assert_eq!(t.name, "content");

    // Recheck after damaging a piece: progress drops, the rest stays verified.
    let victim = moved_root.join(&rels[0]);
    let mut bytes = std::fs::read(&victim).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&victim, &bytes).unwrap();
    engine.recheck(std::slice::from_ref(&id)).await.unwrap();
    let t = wait_for(&mut events, &id, "recheck finds the damage", |t| {
        t.progress < 1.0 && t.progress > 0.0
    })
    .await;
    assert_eq!(Path::new(&t.save_path), moved_root);

    // The new place survives a restart.
    engine.shutdown().await.unwrap();
    let saved = std::fs::read_to_string(data_dir.join("torrents.json")).unwrap();
    assert!(saved.contains("elsewhere"), "{saved}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_torrent_speed_limits_are_validated_and_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    let ids = std::slice::from_ref(&id);

    assert!(engine.set_speed_limits(ids, Some(u32::MAX), None).is_err());
    engine.set_speed_limits(ids, Some(512), Some(0)).unwrap();
    let t = wait_for(&mut events, &id, "limits in the summary", |t| {
        t.dl_limit_kib.is_some()
    })
    .await;
    assert_eq!((t.dl_limit_kib, t.ul_limit_kib), (Some(512), None));

    engine.shutdown().await.unwrap();
    let saved = std::fs::read_to_string(data_dir.join("torrents.json")).unwrap();
    assert!(saved.contains("\"dl_limit_kib\": 512"), "{saved}");
}

/// Range server: `/good/` serves `root`, `/bad/` sends zeros.
async fn range_server(root: PathBuf) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let good_hits = Arc::new(AtomicUsize::new(0));
    let hits = good_hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let root = root.clone();
            let hits = hits.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 8192 {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let req = String::from_utf8_lossy(&req).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let range = req
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("range: bytes=")
                            .map(str::to_string)
                    })
                    .and_then(|r| {
                        let (a, b) = r.trim().split_once('-')?;
                        Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?))
                    });
                let (good, rel) = match (path.strip_prefix("/good/"), path.strip_prefix("/bad/")) {
                    (Some(r), _) => (true, r.to_string()),
                    (_, Some(r)) => (false, r.to_string()),
                    _ => return,
                };
                let Ok(data) = std::fs::read(root.join(&rel)) else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let (a, b) = range.unwrap_or((0, data.len() as u64 - 1));
                let body = if good {
                    hits.fetch_add(1, Ordering::Relaxed);
                    data[a as usize..=b as usize].to_vec()
                } else {
                    vec![0u8; (b - a + 1) as usize]
                };
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    data.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });
    (addr, good_hits)
}

/// Adds a `url-list` to a .torrent without touching the info dict.
fn with_url_list(torrent: &[u8], urls: &[String]) -> Vec<u8> {
    let mut out = b"d8:url-listl".to_vec();
    for u in urls {
        out.extend_from_slice(format!("{}:{u}", u.len()).as_bytes());
    }
    out.push(b'e');
    out.extend_from_slice(&torrent[1..]);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_seed_alone_completes_a_download() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let content = source.join("content");
    let rels: Vec<PathBuf> = make_content(&content).into_iter().map(|(p, _)| p).collect();
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let (addr, good_hits) = range_server(source.clone()).await;
    // A lying server first: its pieces fail the check and it gets dropped.
    let torrent = with_url_list(
        &created.as_bytes().unwrap(),
        &[
            format!("http://{addr}/bad/"),
            format!("http://{addr}/good/"),
        ],
    );
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, torrent).unwrap();

    let downloads = tmp.path().join("downloads");
    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    engine.allow_local_web_seeds();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    // No peers, trackers or DHT: everything comes from the web seed.
    let done = wait_for(&mut events, &id, "download from the web seed", |t| {
        complete(t)
    })
    .await;
    // Nothing was transferred before this run, so both tallies agree.
    assert!(done.session_downloaded > 0);
    assert_eq!(done.session_downloaded, done.downloaded);
    for p in &rels {
        assert_eq!(
            sha(&downloads.join("content").join(p)),
            sha(&content.join(p)),
            "{}",
            p.display()
        );
    }
    assert!(good_hits.load(std::sync::atomic::Ordering::Relaxed) > 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watched_folder_adds_and_renames() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let watch = tmp.path().join("watch");
    std::fs::create_dir_all(&watch).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    for (name, bytes) in [
        ("good.torrent", created.as_bytes().unwrap().to_vec()),
        ("junk.torrent", b"not a torrent".to_vec()),
    ] {
        let p = watch.join(name);
        std::fs::write(&p, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    let data_dir = tmp.path().join("data");
    let mut settings = quiet_settings(&downloads);
    // Riptor's own data folder is refused, like any protected save folder.
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    settings.watched_folders = vec![riptor_core::WatchedFolder {
        path: data_dir.clone(),
        category: None,
        save_path: None,
    }];
    assert!(engine.update_settings(settings.clone()).await.is_err());
    settings.watched_folders = vec![riptor_core::WatchedFolder {
        path: watch.clone(),
        category: None,
        save_path: None,
    }];
    engine.update_settings(settings).await.unwrap();

    let mut events = engine.subscribe();
    let id = created.info_hash().as_string();
    wait_for(&mut events, &id, "added from the watched folder", |t| {
        complete(t)
    })
    .await;
    assert!(watch.join("good.torrent.added").exists());
    assert!(watch.join("junk.torrent.invalid").exists());
    assert!(!watch.join("good.torrent").exists());
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn created_torrent_seeds_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let shared = tmp.path().join("shared");
    let content = shared.join("My Files");
    make_content(&content);
    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let opts = || riptor_core::create::CreateOptions {
        trackers: vec!["udp://tracker.example:6969/announce".into()],
        ..Default::default()
    };
    // Never into Riptor's own folder, never inside the shared folder.
    for bad in [
        data_dir.join("x.torrent"),
        content.join("x.torrent"),
        tmp.path().join("x.txt"),
    ] {
        assert!(engine
            .create_torrent(content.clone(), bad, opts(), false)
            .await
            .is_err());
    }
    let out = tmp.path().join("My Files.torrent");
    let mut events = engine.subscribe();
    let id = engine
        .create_torrent(content.clone(), out.clone(), opts(), true)
        .await
        .unwrap()
        .expect("added");
    assert!(out.exists());
    let t = wait_for(&mut events, &id, "seeding from the original folder", |t| {
        complete(t)
    })
    .await;
    assert_eq!(Path::new(&t.save_path), content);
    assert!(engine.create_progress().is_none());
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_folder_trackers_priorities_and_export() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let content = source.join("content");
    let rels: Vec<PathBuf> = make_content(&content).into_iter().map(|(p, _)| p).collect();
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let (addr, _) = range_server(source.clone()).await;
    let torrent = with_url_list(
        &created.as_bytes().unwrap(),
        &[format!("http://{addr}/good/")],
    );
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, torrent).unwrap();

    let downloads = tmp.path().join("downloads");
    let incomplete = tmp.path().join("incomplete");
    let data_dir = tmp.path().join("data");
    let extra = "udp://tracker.invalid:1337/announce".to_string();
    let settings = Settings {
        incomplete_dir: Some(incomplete.clone()),
        extra_trackers: vec![extra.clone()],
        ..quiet_settings(&downloads)
    };
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    engine.allow_local_web_seeds();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(
            Source::File(torrent_file),
            AddParams {
                start_paused: true,
                ..AddParams::default()
            },
        )
        .await
        .unwrap();

    assert!(engine.trackers(&id).unwrap().contains(&extra));
    let t = wait_for(&mut events, &id, "first tick", |_| true).await;
    assert!(
        Path::new(&t.save_path).starts_with(&incomplete),
        "starts in the incomplete folder: {}",
        t.save_path
    );

    let files = engine.files(&id).unwrap();
    engine
        .set_file_priority(&id, &[files[1].index], riptor_core::FilePriority::High)
        .unwrap();
    assert!(engine
        .set_file_priority(&id, &[10_000], riptor_core::FilePriority::High)
        .is_err());
    let files = engine.files(&id).unwrap();
    assert_eq!(files[1].priority, riptor_core::FilePriority::High);
    assert_eq!(files[0].priority, riptor_core::FilePriority::Normal);

    let out = tmp.path().join("export.torrent");
    engine.export_torrent(&id, &out, false).unwrap();
    assert_eq!(std::fs::read(&out).unwrap().first(), Some(&b'd'));
    let not_torrent = tmp.path().join("notes.txt");
    assert!(engine.export_torrent(&id, &not_torrent, false).is_err());
    std::fs::write(tmp.path().join("keep.torrent"), b"hello").unwrap();
    assert!(engine
        .export_torrent(&id, &tmp.path().join("keep.torrent"), false)
        .is_err());

    engine.resume(std::slice::from_ref(&id)).unwrap();
    wait_for(&mut events, &id, "download", complete).await;
    // Then it moves to the save folder by itself.
    tokio::time::timeout(Duration::from_secs(60), async {
        while !downloads.join("content").join(&rels[0]).exists()
            || incomplete.join("content").exists()
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("moved out of the incomplete folder");
    wait_for(&mut events, &id, "recheck after the move", complete).await;
    for p in &rels {
        assert_eq!(
            sha(&downloads.join("content").join(p)),
            sha(&content.join(p))
        );
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_wait_while_the_drive_is_nearly_full() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let content = source.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let (addr, hits) = range_server(source.clone()).await;
    let torrent = with_url_list(
        &created.as_bytes().unwrap(),
        &[format!("http://{addr}/good/")],
    );
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, torrent).unwrap();

    let downloads = tmp.path().join("downloads");
    let data_dir = tmp.path().join("data");
    // More than any test machine has free.
    let settings = Settings {
        min_free_mib: Some(1024 * 1024),
        ..quiet_settings(&downloads)
    };
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    engine.allow_local_web_seeds();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    wait_for(&mut events, &id, "held for space", |t| {
        t.state == TorrentState::NoSpace
    })
    .await;
    for _ in 0..3 {
        wait_for(&mut events, &id, "still held", |t| {
            t.state == TorrentState::NoSpace
        })
        .await;
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "nothing may download"
    );

    let mut s = engine.settings();
    s.min_free_mib = None;
    engine.update_settings(s).await.unwrap();
    wait_for(&mut events, &id, "download once there's room", complete).await;
    let files = engine.files(&id).unwrap();
    assert!(
        files.iter().all(|f| f.ready == f.size),
        "every file ready from the start"
    );
    let map = engine.piece_map(&id, 50).unwrap();
    assert_eq!(map.have, map.total);
    assert!(map.buckets.iter().all(|b| *b == 255));
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resuming_on_a_nearly_full_drive_downloads_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let content = source.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let (addr, hits) = range_server(source.clone()).await;
    let torrent = with_url_list(
        &created.as_bytes().unwrap(),
        &[format!("http://{addr}/good/")],
    );
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, torrent).unwrap();

    let data_dir = tmp.path().join("data");
    // More than any test machine has free.
    let settings = Settings {
        min_free_mib: Some(1024 * 1024),
        ..quiet_settings(&tmp.path().join("downloads"))
    };
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    engine.allow_local_web_seeds();
    let mut events = engine.subscribe();
    let params = AddParams {
        start_paused: true,
        ..Default::default()
    };
    let id = engine
        .add_direct(Source::File(torrent_file), params)
        .await
        .unwrap();
    // The drive has just been looked at, and won't be again for a few seconds.
    for _ in 0..2 {
        wait_for(&mut events, &id, "added stopped", |t| {
            t.state == TorrentState::Stopped
        })
        .await;
    }
    engine.resume(std::slice::from_ref(&id)).unwrap();
    for _ in 0..3 {
        let t = wait_for(&mut events, &id, "held for space", |t| {
            !matches!(t.state, TorrentState::Stopped | TorrentState::Queued)
        })
        .await;
        assert_eq!(t.state, TorrentState::NoSpace, "it must not start");
    }
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "nothing may download"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_can_be_renamed_and_still_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let content = source.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let (addr, _) = range_server(source.clone()).await;
    let torrent = with_url_list(
        &created.as_bytes().unwrap(),
        &[format!("http://{addr}/good/")],
    );
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, torrent).unwrap();
    let downloads = tmp.path().join("downloads");
    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(&data_dir.join("settings.json"), &quiet_settings(&downloads))
        .unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    engine.allow_local_web_seeds();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    wait_for(&mut events, &id, "download", complete).await;

    let files = engine.files(&id).unwrap();
    let (a, b) = (&files[0], &files[1]);
    let before = sha(&downloads.join("content").join(&a.path));
    for bad in ["../escape.bin", "con", "a/../../b", "", "x<y>.bin"] {
        assert!(
            engine
                .rename_files(&id, &[(a.index, bad.into())])
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    assert!(
        engine
            .rename_files(&id, &[(a.index, b.path.replace('\\', "/"))])
            .await
            .is_err(),
        "two files with one name"
    );

    engine
        .rename_files(&id, &[(a.index, "renamed/first.bin".into())])
        .await
        .unwrap();
    let moved = downloads.join("content").join("renamed").join("first.bin");
    assert_eq!(sha(&moved), before);
    assert!(!downloads.join("content").join(&a.path).exists());
    let t = wait_for(&mut events, &id, "recheck after rename", complete).await;
    assert!(t.progress >= 1.0);
    let after = engine.files(&id).unwrap();
    assert_eq!(after[0].path.replace('\\', "/"), "renamed/first.bin");

    // Trackers, peers and bans.
    let tr = vec!["udp://tracker.example:1337/announce".to_string()];
    engine.set_trackers(&id, &tr).await.unwrap();
    assert_eq!(engine.trackers(&id).unwrap(), tr);
    assert!(engine
        .set_trackers(&id, &["javascript:alert(1)".into()])
        .await
        .is_err());
    for bad in ["nope", "0.0.0.0:6881", "203.0.113.5:0", "224.0.0.1:6881"] {
        assert!(engine.add_peer(&id, bad).is_err(), "{bad}");
    }
    let ip: std::net::IpAddr = "203.0.113.9".parse().unwrap();
    engine.ban_peer(ip).await.unwrap();
    engine.ban_peer(ip).await.unwrap();
    assert_eq!(engine.settings().banned_ips, vec![ip]);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn imported_torrents_find_their_data() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("old-client-downloads");
    let content = source.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let backup = tmp.path().join("resume-files");
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::write(backup.join("abc.torrent"), created.as_bytes().unwrap()).unwrap();
    let save = source.to_string_lossy().into_owned();
    std::fs::write(
        backup.join("abc.fastresume"),
        format!("d6:pausedi0e9:save_path{}:{save}e", save.len()),
    )
    .unwrap();
    std::fs::write(backup.join("orphan.fastresume"), b"d9:save_path1:xe").unwrap();

    let data_dir = tmp.path().join("data");
    riptor_core::state_file::save(
        &data_dir.join("settings.json"),
        &quiet_settings(&tmp.path().join("downloads")),
    )
    .unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    let mut events = engine.subscribe();
    let report = engine.import_from(&backup).await.unwrap();
    assert_eq!((report.added, report.skipped), (1, 1), "{report:?}");
    let id = created.info_hash().as_string();
    // No peers or web seeds: only the existing files can complete it.
    wait_for(&mut events, &id, "existing data recognised", complete).await;
    let again = engine.import_from(&backup).await.unwrap();
    assert_eq!(again.already_present, 1);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn piece_order_follows_the_default_and_can_change() {
    let tmp = tempfile::tempdir().unwrap();
    let downloads = tmp.path().join("downloads");
    let content = downloads.join("content");
    make_content(&content);
    let created = create_torrent(
        &content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(256 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    let data_dir = tmp.path().join("data");
    let mut settings = quiet_settings(&downloads);
    settings.piece_order = riptor_core::PieceOrder::Rarest;
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig {
        data_dir: data_dir.clone(),
    })
    .await
    .unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    let t = wait_for(&mut events, &id, "the summary", |_| true).await;
    assert_eq!(t.piece_order, riptor_core::PieceOrder::Rarest);

    engine
        .set_piece_order(
            std::slice::from_ref(&id),
            riptor_core::PieceOrder::Sequential,
        )
        .unwrap();
    wait_for(&mut events, &id, "the new order", |t| {
        t.piece_order == riptor_core::PieceOrder::Sequential
    })
    .await;
    assert!(engine
        .set_piece_order(&["not a torrent".into()], riptor_core::PieceOrder::Rarest)
        .is_err());

    engine.shutdown().await.unwrap();
    let saved = std::fs::read_to_string(data_dir.join("torrents.json")).unwrap();
    assert!(saved.contains("\"piece_order\": \"sequential\""), "{saved}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rarest_first_download_completes_and_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let seed_content = tmp.path().join("seed").join("content");
    let files = make_content(&seed_content);
    let created = create_torrent(
        &seed_content,
        CreateTorrentOptions {
            name: Some("content"),
            trackers: vec![],
            piece_length: Some(64 * 1024),
        },
        &BlockingSpawner::new(4),
    )
    .await
    .unwrap();
    let hash = created.info_hash();
    let bytes = created.as_bytes().unwrap();
    let torrent_file = tmp.path().join("content.torrent");
    std::fs::write(&torrent_file, &bytes).unwrap();

    let seed_factory = CachedStorageFactory::new(Shared::new(StorageConfig::default()));
    seed_factory.register(
        hash,
        TorrentRoot {
            path: seed_content.clone(),
            owned: false,
            ..Default::default()
        },
    );
    // A slow seed, so the download outlasts the engine's first look at the peers.
    let seeder = Session::new_with_opts(
        tmp.path().to_path_buf(),
        SessionOptions {
            dht: None,
            persistence: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            default_storage_factory: Some(seed_factory.clone().into_boxed()),
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: std::num::NonZeroU32::new(2 * 1024 * 1024),
                download_bps: None,
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let h = seeder
        .add_torrent(
            AddTorrent::from_bytes(bytes),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(seed_content.to_str().unwrap().into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(60), h.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    let seed_addr = SocketAddr::new(
        Ipv4Addr::LOCALHOST.into(),
        seeder.listen_addr().unwrap().port(),
    );

    let downloads = tmp.path().join("downloads");
    let data_dir = tmp.path().join("data");
    let mut settings = quiet_settings(&downloads);
    settings.piece_order = riptor_core::PieceOrder::Rarest;
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    let engine = Engine::start(EngineConfig { data_dir }).await.unwrap();
    let mut events = engine.subscribe();
    let id = engine
        .add_direct(Source::File(torrent_file), AddParams::default())
        .await
        .unwrap();
    // It has to be running before it takes a peer.
    tokio::time::timeout(Duration::from_secs(30), async {
        while engine.add_peer(&id, &seed_addr.to_string()).is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the torrent never started");
    let done = wait_for(&mut events, &id, "the rarest-first download", complete).await;
    assert_eq!(done.piece_order, riptor_core::PieceOrder::Rarest);
    for (rel, len) in &files {
        let got = downloads.join("content").join(rel);
        assert_eq!(
            std::fs::metadata(&got).unwrap().len() as usize,
            *len,
            "{rel:?}"
        );
        assert_eq!(sha(&got), sha(&seed_content.join(rel)), "{rel:?}");
    }
    engine.shutdown().await.unwrap();
    seeder.stop().await;
}
