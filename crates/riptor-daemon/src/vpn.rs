//! riptord's VPN: tunnels come from the root VPN service (`riptor-vpn-helper serve`), which
//! systemd or the container's entrypoint runs for this user.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use riptor_services::vpn::{
    BoxFuture, Keeper, Launcher, Management, Password, Phase, VpnManager, VpnStatus,
};
use riptor_vpn::service::{self, Reply, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tracing::{info, warn};

/// Includes OpenVPN creating its management socket, or wg-quick bringing the tunnel up.
const REPLY_WAIT: Duration = Duration::from_secs(60);
const MAX_REPLY: usize = 4096;

/// Asks the VPN service for tunnels.
pub struct Service {
    uid: u32,
}

impl Default for Service {
    fn default() -> Self {
        Self {
            uid: rustix::process::getuid().as_raw(),
        }
    }
}

/// How to get the service running, for this kind of system.
fn not_running(uid: u32) -> String {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        "the VPN service isn't running in this container. Start it as root (no `user:`) with `cap_add: [NET_ADMIN]` and `devices: [/dev/net/tun]`".into()
    } else {
        format!("the VPN service isn't running for this user. Start it with `sudo systemctl enable --now riptor-vpn@{uid}`")
    }
}

async fn read_reply(s: &mut UnixStream) -> anyhow::Result<Reply> {
    let mut line = Vec::new();
    loop {
        let b = s.read_u8().await.context("the VPN service hung up")?;
        if b == b'\n' {
            break;
        }
        line.push(b);
        if line.len() > MAX_REPLY {
            bail!("the VPN service sent too much");
        }
    }
    serde_json::from_slice(&line).context("the VPN service sent a bad reply")
}

impl Service {
    async fn ask(&self, req: &Request) -> anyhow::Result<UnixStream> {
        let path = service::socket_path(self.uid);
        let mut s = UnixStream::connect(&path)
            .await
            .map_err(|e| anyhow::anyhow!("{} ({e})", not_running(self.uid)))?;
        let mut line = serde_json::to_vec(req)?;
        line.push(b'\n');
        s.write_all(&line).await?;
        let reply = tokio::time::timeout(REPLY_WAIT, read_reply(&mut s))
            .await
            .context("the VPN service didn't answer")??;
        if !reply.ok {
            bail!(
                "{}",
                reply
                    .error
                    .map(|e| service::clean(&e))
                    .unwrap_or_else(|| service::explain(reply.code))
            );
        }
        Ok(s)
    }

    async fn start_openvpn(&self, config: String, password: String) -> anyhow::Result<Management> {
        let s = self.ask(&Request::OpenVpn { config, password }).await?;
        let mgmt = UnixStream::connect(service::mgmt_path(self.uid))
            .await
            .context("couldn't reach OpenVPN's management interface")?;
        let (read, write) = mgmt.into_split();
        Ok(Management {
            read: Box::new(read),
            write: Box::new(write),
            keeper: Some(Box::new(Held(s))),
        })
    }
}

/// The connection to the service: hanging up takes the tunnel down.
struct Held(UnixStream);

impl Keeper for Held {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        let mut s = self.0;
        Box::pin(async move {
            let _ = s.shutdown().await;
            // The service hangs up once the tunnel is gone.
            let mut buf = [0u8; 256];
            while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
        })
    }
}

impl Launcher for Service {
    fn openvpn(
        &self,
        config: String,
        mgmt_password: String,
        _login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Management>> {
        Box::pin(self.start_openvpn(config, mgmt_password))
    }

    fn wireguard(
        &self,
        config: String,
        _login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn Keeper>>> {
        Box::pin(async move {
            let s = self.ask(&Request::WireGuard { config }).await?;
            Ok(Box::new(Held(s)) as Box<dyn Keeper>)
        })
    }

    fn waiting(&self, _typed_password: bool) -> &'static str {
        "Asking the VPN service for a tunnel…"
    }
}

/// Logs each change of phase; messages in between are OpenVPN's own and already logged.
pub fn log_status() -> impl Fn(&VpnStatus) + Send + Sync + 'static {
    let last = std::sync::Mutex::new(Phase::Disconnected);
    move |s: &VpnStatus| {
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if *last == s.phase {
            return;
        }
        *last = s.phase.clone();
        let msg = s.message.as_deref().unwrap_or("");
        match s.phase {
            Phase::Error => warn!(target: "riptor::vpn", "VPN error: {msg}"),
            Phase::Connected => info!(
                target: "riptor::vpn",
                "VPN connected ({})",
                s.local_ip.as_deref().unwrap_or("?")
            ),
            ref p => info!(target: "riptor::vpn", "VPN {p:?} {msg}"),
        }
    }
}

/// Holds the id of the profile `RIPTOR_VPN_CONFIG` made last time.
const FROM_ENV: &str = "from-environment";

/// Replaces the profile `RIPTOR_VPN_CONFIG` made last start, so edits to the file apply,
/// and makes it the one auto-connect uses.
pub fn import_from_env(
    vpn: &VpnManager,
    data_dir: &Path,
    env: &crate::env::Vpn,
) -> anyhow::Result<String> {
    let marker = data_dir.join("vpn").join(FROM_ENV);
    if let Ok(old) = std::fs::read_to_string(&marker) {
        let old = old.trim();
        if vpn.store().get(old).is_ok() {
            vpn.store().delete(old)?;
        }
    }
    let (name, bytes) =
        riptor_vpn::profiles::read_profile_file(&env.config).context("RIPTOR_VPN_CONFIG")?;
    let p = vpn
        .store()
        .import(&name, &bytes)
        .with_context(|| format!("RIPTOR_VPN_CONFIG ({})", env.config.display()))?;
    std::fs::write(&marker, &p.id)?;
    match &env.login {
        Some((u, pw)) => vpn
            .store()
            .set_credentials(&p.id, u, pw)
            .context("RIPTOR_VPN_USERNAME and RIPTOR_VPN_PASSWORD")?,
        None if p.needs_credentials => warn!(
            target: "riptor::vpn",
            "the VPN profile signs in with a username and password: set RIPTOR_VPN_USERNAME and RIPTOR_VPN_PASSWORD"
        ),
        None => {}
    }
    vpn.remember(&p.id);
    let mut prefs = vpn.prefs();
    prefs.auto_connect = true;
    if let Some(on) = env.port_forwarding {
        prefs.port_forwarding = on;
    }
    vpn.set_prefs(prefs)?;
    info!(target: "riptor::vpn", "VPN profile {:?} loaded from RIPTOR_VPN_CONFIG", p.name);
    Ok(p.id)
}

/// Longest wait between reconnect attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Reconnects a tunnel that failed or ended, for as long as it's `wanted`: nobody is watching
/// a server, and the kill switch would hold its torrents for good.
pub async fn keep_up(vpn: Arc<VpnManager>, wanted: Arc<AtomicBool>) {
    let mut backoff = Duration::from_secs(30);
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        match vpn.status().phase {
            Phase::Connected => {
                backoff = Duration::from_secs(30);
                continue;
            }
            Phase::Connecting | Phase::Reconnecting => continue,
            Phase::Disconnected | Phase::Error => {}
        }
        if !wanted.load(Ordering::SeqCst) {
            continue;
        }
        tokio::time::sleep(backoff).await;
        // Someone may have connected or disconnected meanwhile.
        if !wanted.load(Ordering::SeqCst)
            || !matches!(vpn.status().phase, Phase::Disconnected | Phase::Error)
        {
            continue;
        }
        let Some(id) = vpn.default_profile() else {
            continue;
        };
        info!(target: "riptor::vpn", "reconnecting the VPN");
        if let Err(e) = vpn.connect(&id).await {
            warn!(target: "riptor::vpn", "reconnecting the VPN failed: {e:#}");
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Waits for a connect attempt to end one way or the other.
pub async fn settle(vpn: &Arc<VpnManager>, limit: Duration) -> VpnStatus {
    let started = std::time::Instant::now();
    loop {
        let s = vpn.status();
        if !matches!(s.phase, Phase::Connecting) || started.elapsed() > limit {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
