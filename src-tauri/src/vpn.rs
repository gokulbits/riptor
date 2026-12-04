//! Starts the VPN through the elevated helper: UAC on Windows, pkexec on Linux.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context};
use parking_lot::Mutex;
use riptor_services::vpn::{BoxFuture, Keeper, Launcher, Management, Password};
use riptor_vpn::service;
#[cfg(not(target_os = "linux"))]
use tokio::net::TcpStream;

pub use riptor_services::vpn::{VpnManager, VpnPrefs, VpnStatus};

type Halves = (
    Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
);

/// Waits for OpenVPN's management interface, or for the helper to give up.
async fn connect_management(
    helper: &mut crate::elevate::Elevated,
    #[cfg_attr(target_os = "linux", allow(unused_variables))] port: u16,
) -> anyhow::Result<Halves> {
    let started = std::time::Instant::now();
    loop {
        if let Some(code) = helper.exit_code() {
            // Let the stderr reader catch pkexec's last words.
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(why) = helper.auth_failure() {
                bail!(why);
            }
            let stderr = helper.stderr();
            if crate::elevate::no_prompt(code, &stderr) {
                return Err(crate::elevate::NoPrompt.into());
            }
            bail!("{}", helper_failure(code, &stderr));
        }
        #[cfg(target_os = "linux")]
        let attempt = {
            let uid = rustix::process::getuid().as_raw();
            tokio::net::UnixStream::connect(service::mgmt_path(uid))
                .await
                .map(|s| {
                    let (r, w) = s.into_split();
                    (Box::new(r) as _, Box::new(w) as _)
                })
        };
        #[cfg(not(target_os = "linux"))]
        let attempt = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .map(|s| {
                let (r, w) = s.into_split();
                (Box::new(r) as _, Box::new(w) as _)
            });
        match attempt {
            Ok(halves) => return Ok(halves),
            Err(e) if started.elapsed() > MANAGEMENT_WAIT => {
                return Err(
                    anyhow::Error::from(e).context("OpenVPN didn't open its management interface")
                )
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

const MANAGEMENT_WAIT: Duration = Duration::from_secs(20);

fn helper_failure(code: i32, stderr: &str) -> String {
    crate::elevate::pkexec_failure(code, stderr).unwrap_or_else(|| service::explain(code))
}

/// UAC shows this file name, so it reads as a product name.
const HELPER_EXE_WINDOWS: &str = "Riptor VPN Service.exe";

fn helper_path() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("no exe folder")?;
    let mut p = dir.join(if cfg!(windows) {
        HELPER_EXE_WINDOWS
    } else {
        "riptor-vpn-helper"
    });
    // Dev builds: cargo's own output name.
    if cfg!(all(windows, debug_assertions)) && !p.is_file() {
        p = dir.join("riptor-vpn-helper.exe");
    }
    anyhow::ensure!(
        p.is_file(),
        "the VPN helper is missing next to Riptor ({})",
        p.display()
    );
    Ok(p)
}

pub fn openvpn_installed() -> bool {
    #[cfg(windows)]
    {
        // Same lookup as the helper; never PATH.
        let hklm = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
        let from_registry = hklm.open_subkey(r"SOFTWARE\OpenVPN").ok().and_then(|k| {
            k.get_value::<String, _>("exe_path").ok().or_else(|| {
                k.get_value::<String, _>("")
                    .ok()
                    .map(|d| format!(r"{d}\bin\openvpn.exe"))
            })
        });
        from_registry
            .into_iter()
            .chain(Some(
                r"C:\Program Files\OpenVPN\bin\openvpn.exe".to_string(),
            ))
            .any(|p| std::path::Path::new(&p).is_file())
    }
    #[cfg(not(windows))]
    {
        ["/usr/sbin/openvpn", "/usr/bin/openvpn"]
            .iter()
            .any(|p| std::path::Path::new(p).is_file())
    }
}

/// The desktop's way in: an administrator prompt for each connection.
pub struct Elevated {
    /// `<data>/vpn`.
    dir: PathBuf,
    alive: Mutex<Option<std::fs::File>>,
}

impl Elevated {
    pub fn new(data_dir: &std::path::Path) -> Self {
        Self {
            dir: data_dir.join("vpn"),
            alive: Mutex::new(None),
        }
    }

    /// Held for Riptor's lifetime; the helper stops OpenVPN once it's released.
    fn alive_lock(&self) -> anyhow::Result<PathBuf> {
        let path = self.dir.join("vpn-alive.lock");
        let mut held = self.alive.lock();
        if held.is_none() {
            std::fs::create_dir_all(&self.dir)?;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            f.try_lock()
                .map_err(|e| anyhow::anyhow!("locking {}: {e}", path.display()))?;
            *held = Some(f);
        }
        Ok(path)
    }

    async fn start_openvpn(
        &self,
        config: String,
        password: String,
        login: Option<Password>,
    ) -> anyhow::Result<Management> {
        if !openvpn_installed() {
            bail!("OpenVPN isn't installed. Install OpenVPN Community, then try again.");
        }
        // Linux: a Unix socket only this user can open. Elsewhere: loopback TCP.
        let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port();
        let endpoint = if cfg!(target_os = "linux") {
            "unix".to_string()
        } else {
            port.to_string()
        };
        // The helper copies these into an admin-only folder before use.
        let run = self.dir.join("run");
        std::fs::create_dir_all(&run)?;
        let cfg_path = run.join("connect.ovpn");
        let pw_path = run.join("connect.pw");
        std::fs::write(&cfg_path, &config)?;
        std::fs::write(&pw_path, &password)?;
        let helper = helper_path()?;
        let args = vec![
            "openvpn".to_string(),
            cfg_path.to_string_lossy().into_owned(),
            endpoint,
            pw_path.to_string_lossy().into_owned(),
            self.alive_lock()?.to_string_lossy().into_owned(),
        ];
        // The helper stays running as OpenVPN's parent, so it shows under Riptor.
        let mut helper =
            tokio::task::spawn_blocking(move || crate::elevate::start(&helper, &args, login))
                .await??;
        let connected = connect_management(&mut helper, port).await;
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&pw_path);
        let (read, write) = connected?;
        Ok(Management {
            read,
            write,
            keeper: None,
        })
    }

    /// The tunnel lasts as long as we hold the helper's stdin.
    #[cfg(target_os = "linux")]
    async fn start_wireguard(
        &self,
        config: String,
        login: Option<Password>,
    ) -> anyhow::Result<Box<dyn Keeper>> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use tokio::io::{AsyncBufReadExt, BufReader};
        let run = self.dir.join("run");
        std::fs::create_dir_all(&run)?;
        let cfg_path = run.join("connect.conf");
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&cfg_path)?
            .write_all(config.as_bytes())?;
        let args = vec![
            "wireguard".to_string(),
            cfg_path.to_string_lossy().into_owned(),
        ];
        let (mut child, stderr, auth) = crate::elevate::spawn(&helper_path()?, &args, login)?;
        let stdout = child
            .stdout
            .take()
            .context("no output from the VPN helper")?;
        let mut lines = BufReader::new(stdout).lines();
        // Includes the time the user takes to approve the prompt.
        let first = tokio::time::timeout(Duration::from_secs(180), lines.next_line()).await;
        let _ = std::fs::remove_file(&cfg_path);
        if !matches!(&first, Ok(Ok(Some(l))) if l.trim() == "up") {
            drop(child.stdin.take());
            let code = tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|s| s.code());
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(why) = auth.as_ref().and_then(|a| a.failure()) {
                bail!(why);
            }
            if code.is_some_and(|c| crate::elevate::no_prompt(c, &stderr.text())) {
                return Err(crate::elevate::NoPrompt.into());
            }
            if let Some(why) = code.and_then(|c| crate::elevate::pkexec_failure(c, &stderr.text()))
            {
                bail!(why);
            }
            bail!(match code {
                Some(c) if c == service::code::BAD_CONFIG || c == service::code::NO_WIREGUARD => {
                    service::explain(c)
                }
                _ => "WireGuard failed to start".into(),
            });
        }
        Ok(Box::new(HelperStdin(child)))
    }
}

/// Closing the helper's stdin takes WireGuard down.
#[cfg(target_os = "linux")]
struct HelperStdin(tokio::process::Child);

#[cfg(target_os = "linux")]
impl Keeper for HelperStdin {
    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        let mut child = self.0;
        Box::pin(async move {
            drop(child.stdin.take());
            let _ = child.wait().await;
        })
    }
}

impl Launcher for Elevated {
    fn openvpn(
        &self,
        config: String,
        mgmt_password: String,
        login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Management>> {
        Box::pin(self.start_openvpn(config, mgmt_password, login))
    }

    fn wireguard(
        &self,
        config: String,
        login: Option<Password>,
    ) -> BoxFuture<'_, anyhow::Result<Box<dyn Keeper>>> {
        #[cfg(target_os = "linux")]
        return Box::pin(self.start_wireguard(config, login));
        #[cfg(not(target_os = "linux"))]
        {
            drop((config, login));
            Box::pin(async { bail!("WireGuard isn't available on this system") })
        }
    }

    fn waiting(&self, typed_password: bool) -> &'static str {
        if typed_password {
            "Checking your password…"
        } else {
            "Waiting for administrator permission…"
        }
    }

    fn wants_password(&self, e: &anyhow::Error) -> bool {
        e.downcast_ref::<crate::elevate::NoPrompt>().is_some()
    }
}
