//! The shared VPN manager against a scripted OpenVPN, on a real engine bound to loopback.

use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use riptor_core::{Engine, EngineConfig, NetworkMode, Settings};
use riptor_services::vpn::{
    BoxFuture, Keeper, Launcher, Management, Password, Phase, VpnManager, VpnStatus,
};
use riptor_vpn::profiles::ProfileStore;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const OVPN: &str = "client\ndev tun\nremote vpn.example 1194 udp\nauth-user-pass\n<ca>\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n</ca>\n";

async fn engine(data_dir: &Path) -> Arc<Engine> {
    let settings = Settings {
        download_dir: data_dir.join("downloads"),
        dht: false,
        lsd: false,
        upnp: false,
        listen_address: Some(Ipv4Addr::LOCALHOST.into()),
        vpn_required: true,
        ..Settings::default()
    };
    riptor_core::state_file::save(&data_dir.join("settings.json"), &settings).unwrap();
    Engine::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
    })
    .await
    .unwrap()
}

/// What the scripted OpenVPN should do once it's been told the password.
#[derive(Clone, Copy)]
enum Script {
    Connect,
    RejectLogin,
}

#[derive(Default)]
struct Seen {
    config: Mutex<Option<String>>,
    lines: Mutex<Vec<String>>,
    closed: AtomicBool,
}

struct Fake {
    script: Script,
    seen: Arc<Seen>,
    fail: bool,
}

struct Closed(Arc<Seen>);

impl Keeper for Closed {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.0.closed.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// Plays OpenVPN's side of the management interface.
async fn openvpn(io: tokio::io::DuplexStream, password: String, script: Script, seen: Arc<Seen>) {
    let (r, mut w) = tokio::io::split(io);
    let mut lines = BufReader::new(r).lines();
    w.write_all(b"ENTER PASSWORD:").await.unwrap();
    let mut next = async || {
        let l = lines.next_line().await.ok().flatten().unwrap_or_default();
        seen.lines.lock().push(l.clone());
        l
    };
    assert_eq!(next().await, password, "management password first");
    w.write_all(b"SUCCESS: password is correct\r\n")
        .await
        .unwrap();
    for want in ["state on", "log on", "hold release"] {
        assert_eq!(next().await, want);
        w.write_all(b"SUCCESS: ok\r\n").await.unwrap();
    }
    w.write_all(b">PASSWORD:Need 'Auth' username/password\r\n")
        .await
        .unwrap();
    assert_eq!(next().await, r#"username "Auth" "user one""#);
    w.write_all(b"SUCCESS: 'Auth' username entered\r\n")
        .await
        .unwrap();
    assert_eq!(next().await, r#"password "Auth" "p\"w""#);
    w.write_all(b"SUCCESS: 'Auth' password entered\r\n")
        .await
        .unwrap();
    match script {
        Script::Connect => {
            w.write_all(b">STATE:1,CONNECTED,SUCCESS,127.0.0.1,192.0.2.1,1194,,\r\n")
                .await
                .unwrap();
        }
        Script::RejectLogin => {
            w.write_all(b">PASSWORD:Verification Failed: 'Auth' ['bad login']\r\n")
                .await
                .unwrap();
        }
    }
    // Until Riptor tells it to stop.
    while !next().await.is_empty() {}
}

impl Launcher for Fake {
    fn openvpn(
        &self,
        config: String,
        mgmt_password: String,
        login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Management>> {
        assert!(login.is_none());
        *self.seen.config.lock() = Some(config);
        let (ours, theirs) = tokio::io::duplex(4096);
        let (script, seen, fail) = (self.script, self.seen.clone(), self.fail);
        Box::pin(async move {
            if fail {
                anyhow::bail!("the VPN service isn't running");
            }
            tokio::spawn(openvpn(theirs, mgmt_password, script, seen.clone()));
            let (r, w) = tokio::io::split(ours);
            Ok(Management {
                read: Box::new(r),
                write: Box::new(w),
                keeper: Some(Box::new(Closed(seen))),
            })
        })
    }

    fn wireguard(
        &self,
        _config: String,
        _login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn Keeper>>> {
        Box::pin(async { anyhow::bail!("not in this test") })
    }

    fn waiting(&self, _typed_password: bool) -> &'static str {
        "waiting for the fake"
    }
}

struct Setup {
    _tmp: tempfile::TempDir,
    engine: Arc<Engine>,
    vpn: Arc<VpnManager>,
    seen: Arc<Seen>,
    phases: Arc<Mutex<Vec<Phase>>>,
    id: String,
}

async fn setup(script: Script, fail: bool) -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let engine = engine(tmp.path()).await;
    assert_eq!(engine.network(), NetworkMode::Blocked);
    let store = ProfileStore::with_secret_file(tmp.path()).unwrap();
    let p = store.import("Test", OVPN.as_bytes()).unwrap();
    store.set_credentials(&p.id, "user one", "p\"w").unwrap();
    let seen = Arc::new(Seen::default());
    let phases = Arc::new(Mutex::new(Vec::new()));
    let heard = phases.clone();
    let vpn = VpnManager::new(
        engine.clone(),
        tmp.path(),
        store,
        Fake {
            script,
            seen: seen.clone(),
            fail,
        },
        move |s: &VpnStatus| {
            let mut h = heard.lock();
            if h.last() != Some(&s.phase) {
                h.push(s.phase.clone());
            }
        },
    )
    .unwrap();
    Setup {
        _tmp: tmp,
        engine,
        vpn,
        seen,
        phases,
        id: p.id,
    }
}

async fn wait_for(vpn: &VpnManager, what: impl Fn(&VpnStatus) -> bool) -> VpnStatus {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let s = vpn.status();
            if what(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("stuck at {:?}", vpn.status()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connects_pins_the_engine_and_lets_go() {
    let t = setup(Script::Connect, false).await;
    t.vpn.connect(&t.id).await.unwrap();
    let s = wait_for(&t.vpn, |s| s.phase != Phase::Connecting).await;
    assert_eq!(s.phase, Phase::Connected, "{:?}", s.message);
    assert_eq!(s.local_ip.as_deref(), Some("127.0.0.1"));
    match t.engine.network() {
        NetworkMode::Vpn(b) => assert_eq!(b.local_ip, Ipv4Addr::LOCALHOST),
        other => panic!("engine not on the tunnel: {other:?}"),
    }
    // The config OpenVPN got is the app-only one, and the login never went into it.
    let config = t.seen.config.lock().clone().unwrap();
    assert!(config.contains("route-nopull") && config.contains("script-security 1"));
    assert!(!config.contains("user one"));
    assert_eq!(t.vpn.prefs().last_profile.as_deref(), Some(t.id.as_str()));

    t.vpn.disconnect().await;
    assert!(t.seen.closed.load(Ordering::SeqCst), "tunnel kept");
    assert_eq!(t.vpn.status().phase, Phase::Disconnected);
    assert_eq!(
        t.engine.network(),
        NetworkMode::Blocked,
        "the kill switch holds once the tunnel is gone"
    );
    // Connecting starts by clearing whatever was there.
    assert_eq!(
        *t.phases.lock(),
        vec![
            Phase::Disconnected,
            Phase::Connecting,
            Phase::Connected,
            Phase::Disconnected
        ]
    );
    t.engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_login_fails_and_stays_held() {
    let t = setup(Script::RejectLogin, false).await;
    t.vpn.connect(&t.id).await.unwrap();
    let s = wait_for(&t.vpn, |s| s.phase == Phase::Error).await;
    let message = s.message.unwrap_or_default();
    assert!(message.contains("bad login"), "{message}");
    assert_eq!(t.engine.network(), NetworkMode::Blocked);
    // OpenVPN was told to stop.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !t.seen.lines.lock().iter().any(|l| l == "signal SIGTERM") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("OpenVPN wasn't stopped");
    t.vpn.shutdown().await;
    t.engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launcher_failure_is_reported() {
    let t = setup(Script::Connect, true).await;
    let e = t.vpn.connect(&t.id).await.unwrap_err();
    assert!(e.to_string().contains("isn't running"));
    let s = t.vpn.status();
    assert_eq!(s.phase, Phase::Error);
    assert!(!s.needs_password);
    assert_eq!(t.engine.network(), NetworkMode::Blocked);

    // A profile that signs in can't connect without its login.
    t.vpn.store().delete(&t.id).unwrap();
    let p = t.vpn.store().import("No login", OVPN.as_bytes()).unwrap();
    let e = t.vpn.connect(&p.id).await.unwrap_err();
    assert!(e.to_string().contains("username and password first"));
    t.engine.shutdown().await.unwrap();
}
