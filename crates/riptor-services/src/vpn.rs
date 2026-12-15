//! The app-only VPN, shared by the app and `riptord`: a [`Launcher`] gets the tunnel the rights
//! it needs (elevation in the app, the root VPN service headless), and this drives OpenVPN's
//! management interface and pins the engine to the tunnel.

use std::future::Future;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use parking_lot::Mutex;
use riptor_core::{Engine, NetworkMode, VpnBinding};
use riptor_vpn::mgmt::{self, ConnectWatch, Line, Verdict};
use riptor_vpn::natpmp;
use riptor_vpn::profiles::{Kind, Profile, ProfileStore};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::{debug, info, warn};

/// Where VPN lines show in the logs.
const LOG: &str = "riptor::vpn";

/// The account password, for when the desktop can't show its own prompt; wiped when dropped.
pub type Password = zeroize::Zeroizing<String>;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Error,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VpnStatus {
    pub phase: Phase,
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub local_ip: Option<String>,
    pub forwarded_port: Option<u16>,
    pub message: Option<String>,
    /// The desktop showed no password prompt; Riptor can ask for the password itself.
    pub needs_password: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VpnPrefs {
    /// NAT-PMP, if the provider supports it.
    pub port_forwarding: bool,
    /// Reconnect `last_profile` when Riptor starts.
    pub auto_connect: bool,
    pub last_profile: Option<String>,
}

/// A profile as shown to people: no config text, no secrets.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProfileView {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub servers: Vec<String>,
    pub removed: Vec<String>,
    pub needs_credentials: bool,
    pub has_credentials: bool,
    pub app_only_supported: bool,
    pub created: u64,
}

impl ProfileView {
    pub fn new(store: &ProfileStore, p: Profile) -> Self {
        Self {
            has_credentials: p.needs_credentials && store.has_credentials(&p.id),
            app_only_supported: p.app_only_supported(),
            id: p.id,
            name: p.name,
            kind: p.kind,
            servers: p.servers,
            removed: p.removed,
            needs_credentials: p.needs_credentials,
            created: p.created,
        }
    }
}

/// Keeps a tunnel up; closing it takes the tunnel down.
pub trait Keeper: Send {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// OpenVPN's management interface, once it's there.
pub struct Management {
    pub read: Box<dyn AsyncRead + Send + Unpin>,
    pub write: Box<dyn AsyncWrite + Send + Unpin>,
    /// Held while the tunnel is up, when the launcher needs that.
    pub keeper: Option<Box<dyn Keeper>>,
}

/// How a tunnel gets started with the rights it needs.
pub trait Launcher: Send + Sync + 'static {
    /// Starts OpenVPN with a sanitized config, its management interface behind `mgmt_password`.
    fn openvpn(
        &self,
        config: String,
        mgmt_password: String,
        login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Management>>;

    /// Brings WireGuard up; it stays until the keeper is closed.
    fn wireguard(
        &self,
        config: String,
        login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn Keeper>>>;

    /// Shown while the tunnel waits for its rights.
    fn waiting(&self, typed_password: bool) -> &'static str;

    /// Whether this failure means Riptor should ask for the account password itself.
    fn wants_password(&self, _e: &anyhow::Error) -> bool {
        false
    }
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
type Reader = BufReader<Box<dyn AsyncRead + Send + Unpin>>;

struct Conn {
    /// OpenVPN's management interface.
    writer: Option<tokio::sync::Mutex<Writer>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    keeper: Option<Box<dyn Keeper>>,
}

impl Conn {
    async fn close(mut self) {
        if let Some(w) = &self.writer {
            let _ = w.lock().await.write_all(b"signal SIGTERM\n").await;
        }
        for t in self.tasks.drain(..) {
            t.abort();
        }
        if let Some(k) = self.keeper.take() {
            let _ = tokio::time::timeout(Duration::from_secs(15), k.close()).await;
        }
    }
}

/// One at a time: OpenVPN 2.7 can drop or mix up commands sent together.
#[derive(Default)]
struct Commands {
    queue: std::collections::VecDeque<String>,
    waiting: bool,
}

impl Commands {
    fn push(&mut self, c: String) {
        self.queue.push_back(c);
    }

    fn on_line(&mut self, line: &str) {
        if line.starts_with("SUCCESS:") || line.starts_with("ERROR:") {
            self.waiting = false;
        }
    }

    fn next(&mut self) -> Option<String> {
        if self.waiting {
            return None;
        }
        let c = self.queue.pop_front()?;
        self.waiting = true;
        Some(c)
    }
}

/// The profile used last, or the only one that's ready if none has been used yet.
fn startup_profile(
    last: Option<&str>,
    profiles: &[Profile],
    ready: impl Fn(&Profile) -> bool,
) -> Option<String> {
    let usable: Vec<&Profile> = profiles.iter().filter(|p| ready(p)).collect();
    if let Some(p) = last.and_then(|id| usable.iter().find(|p| p.id == id)) {
        return Some(p.id.clone());
    }
    match usable.as_slice() {
        [only] => Some(only.id.clone()),
        _ => None,
    }
}

/// A profile by id, or by a name that only one profile has (any case).
pub fn find_profile(profiles: &[Profile], wanted: &str) -> anyhow::Result<Profile> {
    let wanted = wanted.trim();
    if let Some(p) = profiles.iter().find(|p| p.id == wanted) {
        return Ok(p.clone());
    }
    let named: Vec<&Profile> = profiles
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(wanted))
        .collect();
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no VPN profile is called {wanted:?}"),
        _ => bail!("more than one VPN profile is called {wanted:?}; use its id"),
    }
}

/// A new address is unusable (WSAEADDRNOTAVAIL) until duplicate-address detection ends.
async fn wait_until_bindable(ip: Ipv4Addr) -> anyhow::Result<()> {
    for _ in 0..40 {
        if std::net::UdpSocket::bind((ip, 0)).is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("the VPN address {ip} never became usable")
}

/// Includes OpenVPN's own retries across the profile's servers.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_MGMT_LINE: usize = 64 * 1024;

/// Like `read_line`, except OpenVPN's `ENTER PASSWORD:` prompt has no newline.
async fn next_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    line: &mut String,
) -> std::io::Result<usize> {
    use tokio::io::AsyncBufReadExt;
    let mut bytes = Vec::new();
    loop {
        let buf = r.fill_buf().await?;
        if buf.is_empty() {
            break;
        }
        match buf.iter().position(|b| *b == b'\n') {
            Some(i) => {
                bytes.extend_from_slice(&buf[..=i]);
                r.consume(i + 1);
                break;
            }
            None => {
                let n = buf.len();
                bytes.extend_from_slice(buf);
                r.consume(n);
            }
        }
        if bytes.starts_with(b"ENTER PASSWORD:") {
            break;
        }
        if bytes.len() > MAX_MGMT_LINE {
            return Err(std::io::Error::other("management line too long"));
        }
    }
    line.push_str(&String::from_utf8_lossy(&bytes));
    Ok(bytes.len())
}

type OnStatus = Box<dyn Fn(&VpnStatus) + Send + Sync>;

pub struct VpnManager {
    launcher: Box<dyn Launcher>,
    on_status: OnStatus,
    engine: Arc<Engine>,
    store: ProfileStore,
    dir: PathBuf,
    status: Mutex<VpnStatus>,
    conn: tokio::sync::Mutex<Option<Conn>>,
    prefs: Mutex<VpnPrefs>,
}

impl VpnManager {
    /// `on_status` hears every status change.
    pub fn new(
        engine: Arc<Engine>,
        data_dir: &Path,
        store: ProfileStore,
        launcher: impl Launcher,
        on_status: impl Fn(&VpnStatus) + Send + Sync + 'static,
    ) -> anyhow::Result<Arc<Self>> {
        let dir = data_dir.join("vpn");
        std::fs::create_dir_all(&dir)?;
        let prefs = std::fs::read(dir.join("prefs.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Ok(Arc::new(Self {
            launcher: Box::new(launcher),
            on_status: Box::new(on_status),
            engine,
            store,
            dir,
            status: Mutex::new(VpnStatus::default()),
            conn: tokio::sync::Mutex::new(None),
            prefs: Mutex::new(prefs),
        }))
    }

    pub fn store(&self) -> &ProfileStore {
        &self.store
    }

    pub fn profiles(&self) -> Vec<ProfileView> {
        self.store
            .list()
            .into_iter()
            .map(|p| ProfileView::new(&self.store, p))
            .collect()
    }

    /// Removes a profile and its secrets, disconnecting first if it's the one in use.
    pub async fn delete(&self, id: &str) -> anyhow::Result<()> {
        if self.status().profile_id.as_deref() == Some(id) {
            self.disconnect().await;
        }
        self.store.delete(id)
    }

    pub fn status(&self) -> VpnStatus {
        self.status.lock().clone()
    }

    pub fn prefs(&self) -> VpnPrefs {
        self.prefs.lock().clone()
    }

    /// The caller doesn't choose the profile; that's whichever connected last.
    pub fn set_prefs(&self, mut p: VpnPrefs) -> anyhow::Result<()> {
        p.last_profile = self.prefs.lock().last_profile.clone();
        self.save_prefs(p)
    }

    fn save_prefs(&self, p: VpnPrefs) -> anyhow::Result<()> {
        std::fs::write(self.dir.join("prefs.json"), serde_json::to_vec_pretty(&p)?)?;
        *self.prefs.lock() = p;
        Ok(())
    }

    /// Makes `id` the profile auto-connect uses.
    pub fn remember(&self, id: &str) {
        let mut p = self.prefs();
        if p.last_profile.as_deref() != Some(id) {
            p.last_profile = Some(id.to_string());
            if let Err(e) = self.save_prefs(p) {
                warn!(target: LOG, "saving VPN preferences failed: {e:#}");
            }
        }
    }

    fn ready(&self, p: &Profile) -> bool {
        p.app_only_supported() && (!p.needs_credentials || self.store.has_credentials(&p.id))
    }

    /// The profile used last, or the only one ready to connect.
    pub fn default_profile(&self) -> Option<String> {
        startup_profile(
            self.prefs().last_profile.as_deref(),
            &self.store.list(),
            |p| self.ready(p),
        )
    }

    fn set_status(&self, f: impl FnOnce(&mut VpnStatus)) {
        let s = {
            let mut s = self.status.lock();
            f(&mut s);
            s.clone()
        };
        (self.on_status)(&s);
    }

    async fn fall_back(&self) {
        let mode = if self.engine.kill_switch_on() {
            NetworkMode::Blocked
        } else {
            NetworkMode::Normal
        };
        if let Err(e) = self.engine.set_network(mode).await {
            warn!(target: LOG, "vpn fallback: {e:#}");
        }
    }

    /// Connects the startup profile when auto-connect is on.
    pub async fn auto_connect(self: Arc<Self>) {
        if !self.prefs().auto_connect {
            return;
        }
        let Some(id) = self.default_profile() else {
            info!(target: LOG, "VPN auto-connect is on, but there's no profile ready to connect");
            return;
        };
        if let Err(e) = self.connect(&id).await {
            warn!(target: LOG, "connecting the VPN at startup failed: {e:#}");
        }
    }

    pub async fn connect(self: &Arc<Self>, profile_id: &str) -> anyhow::Result<()> {
        self.connect_with(profile_id, None).await
    }

    /// `password` answers pkexec's own prompt when the desktop has no graphical one (Linux).
    pub async fn connect_with(
        self: &Arc<Self>,
        profile_id: &str,
        password: Option<Password>,
    ) -> anyhow::Result<()> {
        self.disconnect().await;
        let profile: Profile = self.store.get(profile_id)?;
        self.remember(profile_id);
        if !profile.app_only_supported() {
            bail!("This WireGuard profile can't run app-only on Windows yet. Use the provider's OpenVPN config instead.");
        }
        if profile.kind == Kind::OpenVpn
            && profile.needs_credentials
            && !self.store.has_credentials(profile_id)
        {
            bail!("Enter the profile's OpenVPN username and password first.");
        }
        // The tunnel itself has to use the normal connection.
        for server in &profile.servers {
            riptor_net::ledger::record_via(
                riptor_net::ledger::Purpose::VpnServer,
                server,
                riptor_net::ledger::Route::Direct,
                true,
            );
        }
        let asked_password = password.is_some();
        self.set_status(|s| {
            *s = VpnStatus {
                phase: Phase::Connecting,
                profile_id: Some(profile.id.clone()),
                profile_name: Some(profile.name.clone()),
                message: Some(self.launcher.waiting(asked_password).into()),
                // Kept if this attempt fails later on, since a retry needs the password again.
                needs_password: asked_password,
                ..Default::default()
            }
        });
        info!(
            target: LOG,
            "VPN connecting with profile {:?}{}",
            profile.name,
            if asked_password {
                " (admin password typed in Riptor)"
            } else {
                ""
            }
        );
        let started = match profile.kind {
            Kind::OpenVpn => self.start_openvpn(&profile, password).await,
            Kind::WireGuard => self.start_wireguard(&profile, password).await,
        };
        if let Err(e) = started {
            let wants = self.launcher.wants_password(&e);
            warn!(target: LOG, "VPN connect failed: {e:#}");
            self.set_status(|s| {
                s.phase = Phase::Error;
                s.message = Some(format!("{e:#}"));
                // On this desktop every new try needs the password again.
                s.needs_password = wants || asked_password;
            });
            self.fall_back().await;
            return Err(e);
        }
        Ok(())
    }

    async fn start_openvpn(
        self: &Arc<Self>,
        profile: &Profile,
        login: Option<Password>,
    ) -> anyhow::Result<()> {
        let config = self.store.materialize(&profile.id)?;
        let password = mgmt::new_password()?;
        let m = self
            .launcher
            .openvpn(config, password.clone(), login)
            .await?;
        // The password prompt arrives immediately, so the writer must exist first.
        let mut conn = self.conn.lock().await;
        *conn = Some(Conn {
            writer: Some(tokio::sync::Mutex::new(m.write)),
            tasks: Vec::new(),
            keeper: m.keeper,
        });
        let me = self.clone();
        let profile_id = profile.id.clone();
        let reader =
            tokio::spawn(
                async move { me.drive(BufReader::new(m.read), password, profile_id).await },
            );
        let me = self.clone();
        let timeout = tokio::spawn(async move {
            tokio::time::sleep(CONNECT_TIMEOUT).await;
            if matches!(me.status.lock().phase, Phase::Connecting) {
                warn!(target: LOG, "VPN connect timed out");
                me.set_status(|s| {
                    s.phase = Phase::Error;
                    s.message = Some(
                        "Timed out connecting. Try another server from your VPN provider.".into(),
                    );
                });
                me.send("signal SIGTERM\n").await;
            }
        });
        if let Some(c) = conn.as_mut() {
            c.tasks.push(reader);
            c.tasks.push(timeout);
        }
        drop(conn);
        // The reader may already have failed the attempt; keep its reason.
        self.set_status(|s| {
            if s.phase == Phase::Connecting {
                s.message = Some("Connecting…".into());
            }
        });
        Ok(())
    }

    async fn start_wireguard(
        self: &Arc<Self>,
        profile: &Profile,
        login: Option<Password>,
    ) -> anyhow::Result<()> {
        let config = self.store.materialize(&profile.id)?;
        let ip = riptor_vpn::wg::tunnel_ipv4(&config)
            .context("the WireGuard profile has no IPv4 address")?;
        let keeper = self.launcher.wireguard(config, login).await?;
        let watchdog = match self.on_connected(ip).await {
            Ok(w) => w,
            Err(e) => {
                keeper.close().await;
                return Err(e);
            }
        };
        *self.conn.lock().await = Some(Conn {
            writer: None,
            tasks: vec![watchdog],
            keeper: Some(keeper),
        });
        Ok(())
    }

    async fn send(&self, line: &str) {
        if let Some(w) = self
            .conn
            .lock()
            .await
            .as_ref()
            .and_then(|c| c.writer.as_ref())
        {
            let _ = w.lock().await.write_all(line.as_bytes()).await;
        }
    }

    async fn drive(self: Arc<Self>, mut r: Reader, password: String, profile_id: String) {
        let mut line = String::new();
        let mut watchdog: Option<tokio::task::JoinHandle<()>> = None;
        let mut cmds = Commands::default();
        let mut watch = ConnectWatch::default();
        let mut stopping = false;
        loop {
            line.clear();
            match next_line(&mut r, &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if line.starts_with("ERROR:") {
                // It can echo back what we sent.
                debug!(target: LOG, "openvpn: ERROR");
            } else {
                debug!(target: LOG, "openvpn: {}", line.trim_end());
            }
            cmds.on_line(&line);
            let parsed = mgmt::parse(&line);
            match &parsed {
                Line::State { state, .. } => info!(target: LOG, "VPN state: {state}"),
                // OpenVPN's own log, for the Logs view.
                Line::Log { fatal: true, msg } => warn!(target: LOG, "openvpn: {msg}"),
                Line::Log { msg, .. } => info!(target: LOG, "openvpn: {msg}"),
                Line::Fatal(msg) => warn!(target: LOG, "openvpn fatal: {msg}"),
                _ => {}
            }
            // Give up as soon as the attempt can't work, instead of waiting for the timeout.
            let connecting = matches!(self.status.lock().phase, Phase::Connecting);
            let always = matches!(
                parsed,
                Line::AuthFailed(_) | Line::Fatal(_) | Line::Log { fatal: true, .. }
            );
            match watch.on(&parsed) {
                Some(Verdict::Failed(m)) if (connecting || always) && !stopping => {
                    warn!(target: LOG, "VPN connect failed: {m}");
                    stopping = true;
                    self.set_status(|s| {
                        s.phase = Phase::Error;
                        s.message = Some(m);
                    });
                    self.send("signal SIGTERM\n").await;
                }
                Some(Verdict::Retrying(m)) if connecting => {
                    self.set_status(|s| s.message = Some(m))
                }
                _ => {}
            }
            match parsed {
                Line::ManagementPassword => {
                    cmds.push(format!("{password}\n"));
                    cmds.push("state on\n".into());
                    cmds.push("log on\n".into());
                    cmds.push("hold release\n".into());
                }
                Line::Hold => cmds.push("hold release\n".into()),
                Line::NeedCredentials => match self
                    .store
                    .credentials(&profile_id)
                    .ok()
                    .and_then(|(u, p)| mgmt::credentials(&u, &p))
                {
                    Some([u, p]) => {
                        cmds.push(u);
                        cmds.push(p);
                    }
                    None => {
                        self.set_status(|s| {
                            s.phase = Phase::Error;
                            s.message =
                                Some("No OpenVPN username/password saved for this profile".into());
                        });
                        self.send("signal SIGTERM\n").await;
                    }
                },
                Line::State {
                    state, local_ip, ..
                } => match (state.as_str(), local_ip) {
                    ("CONNECTED", Some(ip)) => {
                        if let Some(w) = watchdog.take() {
                            w.abort();
                        }
                        match self.on_connected(ip).await {
                            Ok(w) => watchdog = Some(w),
                            Err(e) => {
                                warn!(target: LOG, "VPN connected but unusable: {e:#}");
                                self.set_status(|s| {
                                    s.phase = Phase::Error;
                                    s.message = Some(format!("{e:#}"));
                                });
                                self.fall_back().await;
                                self.send("signal SIGTERM\n").await;
                            }
                        }
                    }
                    (
                        "RECONNECTING" | "EXITING" | "WAIT" | "AUTH" | "GET_CONFIG" | "ASSIGN_IP"
                        | "ADD_ROUTES" | "RESOLVE" | "TCP_CONNECT",
                        _,
                    ) => {
                        if matches!(self.status.lock().phase, Phase::Connected) {
                            self.fall_back().await;
                            self.set_status(|s| {
                                s.phase = Phase::Reconnecting;
                                s.message = Some(format!(
                                    "Tunnel {}: torrents are held until it's back",
                                    state.to_lowercase()
                                ));
                            });
                        }
                    }
                    _ => {}
                },
                Line::AuthFailed(_) | Line::Fatal(_) | Line::Log { .. } | Line::Other => {}
            }
            if let Some(c) = cmds.next() {
                self.send(&c).await;
            }
        }
        if let Some(w) = watchdog {
            w.abort();
        }
        self.fall_back().await;
        self.set_status(|s| {
            if !matches!(s.phase, Phase::Error) {
                *s = VpnStatus::default();
            }
        });
        info!(target: LOG, "VPN management connection closed");
    }

    async fn on_connected(
        self: &Arc<Self>,
        ip: Ipv4Addr,
    ) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        wait_until_bindable(ip).await?;
        let adapter =
            riptor_core::network::adapter_for_ip(ip).context("couldn't find the VPN adapter")?;
        let mut forwarded = None;
        if self.prefs().port_forwarding {
            match natpmp::map(
                (natpmp::DEFAULT_GATEWAY, natpmp::PORT).into(),
                ip,
                natpmp::Proto::Tcp,
                0,
                60,
            )
            .await
            {
                Ok(m) => forwarded = Some(m.external_port),
                Err(e) => warn!(target: LOG, "port forwarding: {e:#}"),
            }
        }
        self.engine
            .set_network(NetworkMode::Vpn(VpnBinding {
                adapter: adapter.clone(),
                local_ip: ip,
                forwarded_port: forwarded,
            }))
            .await?;
        self.set_status(|s| {
            s.phase = Phase::Connected;
            s.local_ip = Some(ip.to_string());
            s.forwarded_port = forwarded;
            s.message = None;
        });
        info!(target: LOG, "VPN connected on {adapter} ({ip})");

        // Watchdog. Also renews the port mapping.
        let me = self.clone();
        Ok(tokio::spawn(async move {
            let mut tick = 0u32;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if riptor_core::network::adapter_for_ip(ip).is_none() {
                    warn!(target: LOG, "VPN adapter disappeared; blocking");
                    me.fall_back().await;
                    me.set_status(|s| {
                        s.phase = Phase::Reconnecting;
                        s.message = Some("VPN adapter disappeared: torrents are held".into());
                    });
                    return;
                }
                tick += 1;
                if let (Some(port), true) = (forwarded, tick.is_multiple_of(45)) {
                    for proto in [natpmp::Proto::Tcp, natpmp::Proto::Udp] {
                        if let Err(e) = natpmp::map(
                            (natpmp::DEFAULT_GATEWAY, natpmp::PORT).into(),
                            ip,
                            proto,
                            port,
                            60,
                        )
                        .await
                        {
                            warn!(target: LOG, "port forwarding renewal: {e:#}");
                        }
                    }
                }
            }
        }))
    }

    /// For quitting: no session restart.
    pub async fn shutdown(&self) {
        if let Some(c) = self.conn.lock().await.take() {
            c.close().await;
        }
    }

    pub async fn disconnect(&self) {
        let conn = self.conn.lock().await.take();
        if let Some(c) = conn {
            c.close().await;
            self.fall_back().await;
        }
        self.set_status(|s| *s = VpnStatus::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn password_prompt_without_newline_is_read() {
        let (mut ours, theirs) = tokio::io::duplex(64);
        let mut r = BufReader::new(theirs);
        // Exactly what OpenVPN 2.7 sends, then it waits.
        ours.write_all(b"ENTER PASSWORD:").await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), next_line(&mut r, &mut line))
            .await
            .expect("hung waiting for a newline")
            .unwrap();
        assert_eq!(mgmt::parse(&line), Line::ManagementPassword);

        ours.write_all(b"SUCCESS: password is correct\r\n>HOLD:Waiting for hold release:0\r\n")
            .await
            .unwrap();
        line.clear();
        next_line(&mut r, &mut line).await.unwrap();
        assert!(line.starts_with("SUCCESS"));
        line.clear();
        next_line(&mut r, &mut line).await.unwrap();
        assert_eq!(mgmt::parse(&line), Line::Hold);
        drop(ours);
        line.clear();
        assert_eq!(next_line(&mut r, &mut line).await.unwrap(), 0);
    }

    fn profile(id: &str, name: &str, creds: bool) -> Profile {
        Profile {
            id: id.into(),
            name: name.into(),
            kind: Kind::OpenVpn,
            config: String::new(),
            needs_credentials: creds,
            servers: Vec::new(),
            removed: Vec::new(),
            dns: Vec::new(),
            created: 0,
        }
    }

    #[test]
    fn startup_profile_prefers_the_last_one_then_the_only_one() {
        let p = |id: &str, creds: bool| profile(id, id, creds);
        let all = [p("a", false), p("b", false), p("needs-login", true)];
        let ready = |pr: &Profile| !pr.needs_credentials;
        assert_eq!(
            startup_profile(Some("b"), &all, ready).as_deref(),
            Some("b")
        );
        // Never used: ambiguous with two ready profiles.
        assert_eq!(startup_profile(None, &all, ready), None);
        assert_eq!(
            startup_profile(None, &all[1..], ready).as_deref(),
            Some("b")
        );
        // The last one was deleted or lost its login: fall back to the only ready one.
        assert_eq!(
            startup_profile(Some("gone"), &all[1..], ready).as_deref(),
            Some("b")
        );
        assert_eq!(startup_profile(Some("needs-login"), &all[2..], ready), None);
    }

    #[test]
    fn profiles_are_found_by_id_or_unique_name() {
        let all = [
            profile("0123456789abcdef", "Home NL", false),
            profile("fedcba9876543210", "US", false),
            profile("1111111111111111", "us", false),
        ];
        assert_eq!(find_profile(&all, "home nl").unwrap().id, all[0].id);
        assert_eq!(find_profile(&all, "fedcba9876543210").unwrap().name, "US");
        assert!(find_profile(&all, "US")
            .unwrap_err()
            .to_string()
            .contains("use its id"));
        assert!(find_profile(&all, "nowhere").is_err());
    }

    #[test]
    fn commands_wait_for_each_reply() {
        let mut c = Commands::default();
        for cmd in ["pw\n", "state on\n", "hold release\n"] {
            c.push(cmd.into());
        }
        assert_eq!(c.next().as_deref(), Some("pw\n"));
        assert_eq!(c.next(), None);
        c.on_line(">INFO:OpenVPN Management Interface Version 6\r\n");
        assert_eq!(c.next(), None);
        c.on_line("SUCCESS: password is correct\r\n");
        assert_eq!(c.next().as_deref(), Some("state on\n"));
        c.on_line("ERROR: whatever\r\n");
        assert_eq!(c.next().as_deref(), Some("hold release\n"));
        c.on_line("SUCCESS: hold release succeeded\r\n");
        assert_eq!(c.next(), None);
    }
}
