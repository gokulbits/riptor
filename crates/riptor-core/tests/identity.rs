//! What a tracker and a peer learn about the client, with and without anonymous mode.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use riptor_core::{Engine, EngineConfig, Settings};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

struct Seen {
    user_agent: Option<String>,
    announced_id: Vec<u8>,
    handshake_id: Vec<u8>,
    extended: Vec<u8>,
}

async fn engine(data_dir: &Path, settings: Settings) -> Arc<Engine> {
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    Engine::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
    })
    .await
    .unwrap()
}

/// A tracker on 127.0.0.1 that hands each request's head to the test.
async fn tracker() -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
                let body = b"d8:intervali1800e5:peers0:e";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
                let _ = s.write_all(body).await;
            });
        }
    });
    (format!("http://{addr}/announce"), rx)
}

fn query<'a>(head: &'a str, key: &str) -> &'a str {
    let target = head.split(' ').nth(1).unwrap();
    let q = target.split_once('?').unwrap().1;
    q.split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("no {key} in {target}"))
}

fn unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    })
}

/// Seeds a torrent with one tracker, then connects to the engine as a peer.
async fn observe(anonymous: bool) -> Seen {
    let tmp = tempfile::tempdir().unwrap();
    let (url, mut announces) = tracker().await;
    let content = tmp.path().join("shared").join("Who");
    std::fs::create_dir_all(&content).unwrap();
    std::fs::write(content.join("file.bin"), vec![7u8; 50_000]).unwrap();
    // On loopback the announce carries a placeholder port, so pick the real one here.
    let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let settings = Settings {
        download_dir: tmp.path().join("downloads"),
        dht: false,
        lsd: false,
        upnp: false,
        listen_address: Some(Ipv4Addr::LOCALHOST.into()),
        listen_port: port,
        anonymous_mode: anonymous,
        ..Settings::default()
    };
    let engine = engine(&tmp.path().join("data"), settings).await;
    engine
        .create_torrent(
            content,
            tmp.path().join("Who.torrent"),
            riptor_core::create::CreateOptions {
                trackers: vec![url],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap()
        .unwrap();

    let head = tokio::time::timeout(Duration::from_secs(60), announces.recv())
        .await
        .expect("no announce")
        .unwrap();
    let info_hash = unescape(query(&head, "info_hash"));
    let announced_id = unescape(query(&head, "peer_id"));

    let (handshake_id, extended) = tokio::time::timeout(Duration::from_secs(30), async {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut hello = vec![19u8];
        hello.extend_from_slice(b"BitTorrent protocol");
        hello.extend_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
        hello.extend_from_slice(&info_hash);
        hello.extend_from_slice(b"-XX0000-testtesttest");
        s.write_all(&hello).await.unwrap();
        let mut theirs = [0u8; 68];
        s.read_exact(&mut theirs).await.unwrap();
        loop {
            let len = s.read_u32().await.unwrap() as usize;
            assert!(len < 1 << 20);
            let mut msg = vec![0u8; len];
            s.read_exact(&mut msg).await.unwrap();
            if msg.len() >= 2 && msg[0] == 20 && msg[1] == 0 {
                return (theirs[48..].to_vec(), msg[2..].to_vec());
            }
        }
    })
    .await
    .expect("no extended handshake");
    engine.shutdown().await.unwrap();
    Seen {
        user_agent: header(&head, "user-agent"),
        announced_id,
        handshake_id,
        extended,
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_and_trackers_see_riptor() {
    let seen = observe(false).await;
    let name = format!("Riptor {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(seen.user_agent.as_deref(), Some(name.as_str()));
    assert_eq!(seen.announced_id, seen.handshake_id);
    assert!(
        seen.handshake_id.starts_with(b"-RP"),
        "{:?}",
        seen.handshake_id
    );
    assert_eq!(seen.handshake_id[7], b'-');
    let v = format!("1:v{}:{name}", name.len());
    assert!(contains(&seen.extended, v.as_bytes()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_mode_names_no_client_anywhere() {
    let seen = observe(true).await;
    assert_eq!(seen.user_agent, None);
    assert_eq!(seen.announced_id, seen.handshake_id);
    let id = librqbit_core::hash_id::Id20::new(seen.handshake_id.clone().try_into().unwrap());
    assert!(!riptor_core::identity::names_a_client(&id));
    for name in [&b"Riptor"[..], b"rqbit", b"-RP", b"-rQ"] {
        assert!(!contains(&seen.handshake_id, name));
        assert!(!contains(&seen.extended, name));
    }
    assert!(
        !contains(&seen.extended, b"1:v"),
        "the handshake names a client"
    );
    // It's still a real extended handshake.
    assert!(contains(&seen.extended, b"11:ut_metadata"));
}

#[tokio::test]
async fn the_dht_node_id_names_no_client() {
    use librqbit::dht::{names_a_client, DhtConfig, DhtState, Id20};
    let dht = DhtState::with_config(DhtConfig {
        listen_addr: Some((Ipv4Addr::LOCALHOST, 0).into()),
        bootstrap_addrs: Some(Vec::new()),
        ..Default::default()
    })
    .await
    .unwrap();
    let id = dht.with_routing_tables(|v4, _| v4.id());
    assert!(!names_a_client(&id), "{id:?}");
    dht.cancellation_token().cancel();
    // What older versions saved in dht.json, and is replaced when loaded.
    let mut old = [7u8; 20];
    old[..8].copy_from_slice(b"-rQ9010-");
    assert!(names_a_client(&Id20::new(old)));
}
