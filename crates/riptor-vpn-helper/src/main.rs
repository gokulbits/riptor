//! Elevated VPN helper: `openvpn <config> <port|unix> <password-file> <alive-lock>`,
//! `wireguard <config>` (Linux), or `serve --uid <uid>` (Linux: the VPN service for riptord).
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod serve;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure};
use riptor_vpn::service::code;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("openvpn") if args.len() == 5 => openvpn(&args[1], &args[2], &args[3], &args[4]),
        #[cfg(target_os = "linux")]
        Some("wireguard") if args.len() == 2 => wireguard(&args[1]),
        #[cfg(target_os = "linux")]
        Some("serve") if args.len() == 3 && args[1] == "--uid" => serve::run(&args[2]),
        _ => {
            eprintln!(
                "usage: riptor-vpn-helper openvpn <config> <management-port | unix> <password-file> <alive-lock>"
            );
            #[cfg(target_os = "linux")]
            eprintln!("       riptor-vpn-helper serve --uid <uid>");
            std::process::exit(code::USAGE);
        }
    };
    if let Err((code, e)) = result {
        eprintln!("riptor-vpn-helper: {e:#}");
        std::process::exit(code);
    }
}

type Res = Result<(), (i32, anyhow::Error)>;

fn fail(code: i32) -> impl FnOnce(anyhow::Error) -> (i32, anyhow::Error) {
    move |e| (code, e)
}

fn read_small(p: &str, max: usize) -> anyhow::Result<Vec<u8>> {
    let len = std::fs::metadata(p)?.len() as usize;
    ensure!(len <= max, "{p} is too large");
    Ok(std::fs::read(p)?)
}

/// Where OpenVPN's management interface listens.
enum Mgmt {
    Tcp(u16),
    #[cfg(target_os = "linux")]
    Unix {
        uid: u32,
        path: PathBuf,
    },
}

#[cfg(target_os = "linux")]
fn wireguard(config: &str) -> Res {
    let raw =
        read_small(config, riptor_vpn::wg::MAX_PROFILE_BYTES).map_err(fail(code::BAD_CONFIG))?;
    linux::start_wireguard(&raw, linux::announce_up, linux::wait_for_stdin_close)
}

/// Riptor keeps this file locked while it runs.
const ALIVE_FILE: &str = "vpn-alive.lock";

fn openvpn(config: &str, port: &str, pw_file: &str, alive: &str) -> Res {
    let alive = open_alive(alive).map_err(fail(code::USAGE))?;
    let mgmt = match port {
        #[cfg(target_os = "linux")]
        "unix" => {
            let uid = linux::caller_uid().map_err(|e| (code::USAGE, anyhow::anyhow!(e)))?;
            Mgmt::Unix {
                uid,
                path: riptor_vpn::service::mgmt_path(uid),
            }
        }
        p => Mgmt::Tcp(
            p.parse()
                .ok()
                .filter(|p| *p >= 1024)
                .ok_or_else(|| (code::USAGE, anyhow::anyhow!("bad port")))?,
        ),
    };
    let raw =
        read_small(config, riptor_vpn::ovpn::MAX_PROFILE_BYTES).map_err(fail(code::BAD_CONFIG))?;
    let password = String::from_utf8(read_small(pw_file, 256).map_err(fail(code::USAGE))?)
        .map_err(|_| (code::USAGE, anyhow::anyhow!("password file is not text")))?;
    run_openvpn(&raw, password.trim(), mgmt, lock_released(alive), || {})
}

fn check_mgmt_password(password: &str) -> Res {
    if password.len() < 16 || !password.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err((
            code::USAGE,
            anyhow::anyhow!("weak or malformed management password"),
        ));
    }
    Ok(())
}

/// Starts OpenVPN with a re-sanitized config, calls `ready` once its management interface is
/// there, and runs until OpenVPN exits or `gone` is set.
fn run_openvpn(
    raw: &[u8],
    password: &str,
    mgmt: Mgmt,
    gone: Arc<AtomicBool>,
    ready: impl FnOnce(),
) -> Res {
    check_mgmt_password(password)?;
    let sanitized = riptor_vpn::ovpn::sanitize(raw).map_err(|e| (code::BAD_CONFIG, e.into()))?;
    #[cfg(target_os = "linux")]
    if let Mgmt::Unix { uid, .. } = &mgmt {
        linux::socket_dir(*uid).map_err(|e| (code::START_FAILED, e.into()))?;
    }

    let exe = openvpn_exe().map_err(fail(code::NO_OPENVPN))?;
    let dir = private_dir().map_err(fail(code::START_FAILED))?;
    let pid_file = dir.join(match &mgmt {
        // One per user, so two users' services don't stop each other's tunnels.
        #[cfg(target_os = "linux")]
        Mgmt::Unix { uid, .. } => format!("openvpn-{uid}.pid"),
        Mgmt::Tcp(_) => "openvpn.pid".to_string(),
    });
    stop_previous(&pid_file, &exe);
    let tag = std::process::id().to_string();
    let cfg_path = dir.join(format!("riptor-{tag}.ovpn"));
    let pw_path = dir.join(format!("riptor-{tag}.pw"));
    std::fs::write(&cfg_path, sanitized.config).map_err(|e| (code::START_FAILED, e.into()))?;
    std::fs::write(&pw_path, format!("{password}\n"))
        .map_err(|e| (code::START_FAILED, e.into()))?;

    let mut cmd = Command::new(&exe);
    cmd.arg("--config").arg(&cfg_path).arg("--management");
    match &mgmt {
        Mgmt::Tcp(port) => {
            cmd.args(["127.0.0.1", &port.to_string()]);
        }
        #[cfg(target_os = "linux")]
        Mgmt::Unix { path, .. } => {
            cmd.arg(path).arg("unix");
        }
    }
    cmd.arg(&pw_path)
        .args([
            "--management-hold",
            "--management-query-passwords",
            "--script-security",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW; not detached, so it stays under Riptor in Task Manager.
        cmd.creation_flags(0x0800_0000);
    }
    let cleanup = || {
        let _ = std::fs::remove_file(&pw_path);
        let _ = std::fs::remove_file(&cfg_path);
        let _ = std::fs::remove_file(&pid_file);
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup();
            return Err((code::START_FAILED, anyhow::anyhow!("starting OpenVPN: {e}")));
        }
    };
    let _ = std::fs::write(&pid_file, child.id().to_string());

    #[cfg(target_os = "linux")]
    if let Mgmt::Unix { uid, path } = &mgmt {
        if let Err(e) = linux::claim_socket(path, *uid, Duration::from_secs(15)) {
            let _ = child.kill();
            let _ = child.wait();
            cleanup();
            return Err((code::START_FAILED, e.into()));
        }
    }
    ready();

    let status = supervise(&mut child, &gone);
    cleanup();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) if gone.load(Ordering::SeqCst) => Ok(()),
        Ok(s) => Err((
            code::START_FAILED,
            anyhow::anyhow!("OpenVPN exited with {s}"),
        )),
        Err(e) => Err((code::START_FAILED, e.into())),
    }
}

/// Set once Riptor releases its lock, which the OS does even if Riptor crashes.
fn lock_released(alive: File) -> Arc<AtomicBool> {
    let gone = Arc::new(AtomicBool::new(false));
    let flag = gone.clone();
    std::thread::spawn(move || {
        let _ = alive.lock_shared();
        flag.store(true, Ordering::SeqCst);
    });
    gone
}

/// Runs until OpenVPN exits, and stops it if Riptor goes away first.
fn supervise(child: &mut Child, gone: &AtomicBool) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if gone.load(Ordering::SeqCst) {
            return stop(child);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Asks OpenVPN to finish first where that's possible, so it takes its routes down itself.
fn stop(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        let asked = Command::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if asked {
            for _ in 0..25 {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    let _ = child.kill();
    child.wait()
}

/// Riptor's lock file: a plain file, never a link.
fn open_alive(p: &str) -> anyhow::Result<File> {
    let path = Path::new(p);
    ensure!(
        path.is_absolute() && path.file_name().is_some_and(|n| n == ALIVE_FILE),
        "bad lock file"
    );
    let meta = std::fs::symlink_metadata(path)?;
    ensure!(meta.file_type().is_file(), "lock file is not a plain file");
    Ok(File::open(path)?)
}

/// The OpenVPN we started last time, if nobody got to stop it.
fn stop_previous(pid_file: &Path, exe: &Path) {
    let pid = std::fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let _ = std::fs::remove_file(pid_file);
    let Some(pid) = pid else { return };
    #[cfg(windows)]
    {
        let _ = exe;
        let sys = system32();
        let listed = Command::new(sys.join("tasklist.exe"))
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase())
            .unwrap_or_default();
        if listed.starts_with("\"openvpn.exe\"") {
            let _ = Command::new(sys.join("taskkill.exe"))
                .args(["/PID", &pid.to_string(), "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    #[cfg(not(windows))]
    {
        if std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| p == exe) {
            let _ = Command::new("/bin/kill")
                .arg(pid.to_string())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Never the environment: the caller picks that, and this runs elevated.
#[cfg(windows)]
fn from_hklm(subkey: &str, name: &str, fallback: &str) -> PathBuf {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(subkey)
        .ok()
        .and_then(|k| k.get_value::<String, _>(name).ok())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(|| PathBuf::from(fallback))
}

#[cfg(windows)]
fn system32() -> PathBuf {
    from_hklm(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
        "SystemRoot",
        r"C:\Windows",
    )
    .join("System32")
}

#[cfg(windows)]
fn program_data() -> PathBuf {
    from_hklm(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders",
        "Common AppData",
        r"C:\ProgramData",
    )
}

/// Never PATH.
fn openvpn_exe() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_LOCAL_MACHINE;
        let hklm = winreg::RegKey::predef(HKEY_LOCAL_MACHINE);
        let mut candidates = Vec::new();
        if let Ok(k) = hklm.open_subkey(r"SOFTWARE\OpenVPN") {
            if let Ok(p) = k.get_value::<String, _>("exe_path") {
                candidates.push(PathBuf::from(p));
            }
            if let Ok(p) = k.get_value::<String, _>("") {
                candidates.push(Path::new(&p).join("bin").join("openvpn.exe"));
            }
        }
        candidates.push(PathBuf::from(r"C:\Program Files\OpenVPN\bin\openvpn.exe"));
        for c in candidates {
            if c.is_absolute() && c.is_file() {
                return Ok(c);
            }
        }
        bail!("OpenVPN is not installed")
    }
    #[cfg(not(windows))]
    {
        for c in ["/usr/sbin/openvpn", "/usr/bin/openvpn"] {
            if Path::new(c).is_file() {
                return Ok(PathBuf::from(c));
            }
        }
        bail!("OpenVPN is not installed")
    }
}

fn private_dir() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    {
        let dir = program_data().join("Riptor").join("vpn");
        std::fs::create_dir_all(&dir)?;
        // SYSTEM and Administrators only.
        let icacls = system32().join("icacls.exe");
        let ok = Command::new(icacls)
            .arg(&dir)
            .args([
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| anyhow::anyhow!("running icacls: {e}"))?
            .success();
        ensure!(ok, "could not restrict permissions on {}", dir.display());
        Ok(dir)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let dir = PathBuf::from("/run/riptor-vpn");
        if !dir.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        let meta = std::fs::symlink_metadata(&dir)?;
        ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "{} is not a plain folder",
            dir.display()
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(dir)
    }
}
