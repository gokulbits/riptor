//! `serve --uid <uid>`: the VPN service for riptord, run as root by systemd or a container's
//! entrypoint. Only `uid` may connect; each connection asks for one tunnel, which lasts until
//! either side hangs up.

use std::io::{BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use riptor_vpn::service::{self, code, Reply, Request};

use crate::{linux, Mgmt, Res};

/// Time a client gets to send its request.
const REQUEST_WAIT: Duration = Duration::from_secs(30);

pub fn run(uid: &str) -> Res {
    let uid: u32 = uid
        .parse()
        .map_err(|_| (code::USAGE, anyhow::anyhow!("--uid needs a number")))?;
    let listener = listen(uid).map_err(|e| (code::START_FAILED, e))?;
    eprintln!(
        "riptor-vpn-helper: serving user {uid} at {}",
        service::socket_path(uid).display()
    );
    // One tunnel at a time: the next client waits until this one is done.
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        if let Err(e) = handle(stream, uid) {
            eprintln!("riptor-vpn-helper: {e:#}");
        }
    }
    Ok(())
}

fn listen(uid: u32) -> anyhow::Result<UnixListener> {
    linux::socket_dir(uid)?;
    let path = service::socket_path(uid);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    // Until these land, the peer check below still turns everyone else away.
    std::os::unix::fs::lchown(&path, Some(uid), None)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn peer_uid(s: &UnixStream) -> std::io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(s)?.uid.as_raw())
}

fn reply(mut s: &UnixStream, r: &Reply) {
    if let Ok(mut line) = serde_json::to_vec(r) {
        line.push(b'\n');
        let _ = s.write_all(&line);
    }
}

/// Set once the client hangs up; anything it sends meanwhile is ignored.
fn hang_up_watch(mut r: impl Read + Send + 'static, gone: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while matches!(r.read(&mut buf), Ok(n) if n > 0) {}
        gone.store(true, Ordering::SeqCst);
    });
}

fn handle(stream: UnixStream, uid: u32) -> anyhow::Result<()> {
    match peer_uid(&stream) {
        Ok(p) if p == uid => {}
        Ok(p) => {
            reply(&stream, &Reply::failed(code::USAGE, "not your VPN service"));
            anyhow::bail!("refused a connection from user {p}");
        }
        Err(e) => anyhow::bail!("couldn't identify a client: {e}"),
    }
    stream.set_read_timeout(Some(REQUEST_WAIT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let req = match service::read_request(&mut reader) {
        Ok(r) => r,
        Err(e) => {
            reply(&stream, &Reply::failed(code::USAGE, format!("{e:#}")));
            return Err(e.context("bad request"));
        }
    };
    stream.set_read_timeout(None)?;

    let gone = Arc::new(AtomicBool::new(false));
    let replied = AtomicBool::new(false);
    let ready = || {
        replied.store(true, Ordering::SeqCst);
        reply(&stream, &Reply::ok());
    };
    let result = match req {
        Request::OpenVpn { config, password } => {
            let mgmt = Mgmt::Unix {
                uid,
                path: service::mgmt_path(uid),
            };
            let watch = gone.clone();
            crate::run_openvpn(config.as_bytes(), &password, mgmt, gone.clone(), || {
                ready();
                hang_up_watch(reader, watch);
            })
        }
        Request::WireGuard { config } => linux::start_wireguard(config.as_bytes(), ready, || {
            let mut buf = [0u8; 256];
            while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
        }),
    };
    if let Err((c, e)) = &result {
        if !replied.load(Ordering::SeqCst) {
            reply(&stream, &Reply::failed(*c, format!("{e:#}")));
        }
    }
    // Wakes the hang-up watcher too, since it reads a copy of this socket.
    let _ = stream.shutdown(Shutdown::Both);
    result.map_err(|(_, e)| e)
}
