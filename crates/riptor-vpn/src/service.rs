//! The VPN service for headless Riptor and containers: `riptor-vpn-helper serve` runs as root
//! and starts the tunnel for one user, who asks over a socket only they can open.

use std::io::BufRead;
use std::path::PathBuf;

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

/// What the helper exits with, or answers with in service mode.
pub mod code {
    pub const USAGE: i32 = 2;
    pub const BAD_CONFIG: i32 = 3;
    pub const NO_OPENVPN: i32 = 4;
    pub const START_FAILED: i32 = 5;
    pub const NO_WIREGUARD: i32 = 6;
}

/// What a helper code means, for people.
pub fn explain(code: i32) -> String {
    match code {
        0 => "OpenVPN stopped before Riptor could talk to it".into(),
        code::USAGE => "the VPN helper was started incorrectly".into(),
        code::BAD_CONFIG => "the profile was rejected by the VPN helper".into(),
        code::NO_OPENVPN => "OpenVPN isn't installed".into(),
        code::START_FAILED => "OpenVPN failed to start (is another VPN using the adapter?)".into(),
        code::NO_WIREGUARD => "WireGuard tools (wg-quick) aren't installed".into(),
        c => format!("the VPN helper failed (code {c})"),
    }
}

/// Root-owned and enterable by anyone, so a user can't swap what's inside for a link.
pub const SOCKET_ROOT: &str = "/run/riptor-vpn-sock";

/// `/run/riptor-vpn-sock/<uid>`: holds the user's service and management sockets.
pub fn user_dir(uid: u32) -> PathBuf {
    PathBuf::from(SOCKET_ROOT).join(uid.to_string())
}

/// Where the service listens for `uid`.
pub fn socket_path(uid: u32) -> PathBuf {
    user_dir(uid).join("service.sock")
}

/// Where OpenVPN's management interface is, handed to `uid`.
pub fn mgmt_path(uid: u32) -> PathBuf {
    user_dir(uid).join("mgmt.sock")
}

/// A request line can hold the largest profile, escaped.
pub const MAX_REQUEST: usize = 2 * crate::ovpn::MAX_PROFILE_BYTES + 1024;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Starts OpenVPN; the management interface opens at [`mgmt_path`].
    #[serde(rename = "openvpn")]
    OpenVpn {
        config: String,
        /// For the management interface.
        password: String,
    },
    #[serde(rename = "wireguard")]
    WireGuard { config: String },
}

/// The one answer to a request. The tunnel then lasts until either side closes the connection.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub code: i32,
    #[serde(default)]
    pub error: Option<String>,
}

impl Reply {
    pub fn ok() -> Self {
        Self {
            ok: true,
            code: 0,
            error: None,
        }
    }

    pub fn failed(code: i32, error: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            code,
            error: Some(clean(&error.to_string())),
        }
    }
}

/// Text from the other side: no control characters, bounded.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(500)
        .collect()
}

/// One line of at most `max` bytes, newline excluded.
pub fn read_line(r: &mut impl BufRead, max: usize) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut line = Vec::new();
    r.take(max as u64 + 1).read_until(b'\n', &mut line)?;
    if line.last() == Some(&b'\n') {
        line.pop();
    } else {
        ensure!(line.len() <= max, "request too long");
        if line.is_empty() {
            bail!("connection closed");
        }
        bail!("request not finished");
    }
    Ok(line)
}

/// The management password is ours, so it's checked like one.
pub fn read_request(r: &mut impl BufRead) -> anyhow::Result<Request> {
    let line = read_line(r, MAX_REQUEST)?;
    let req: Request = serde_json::from_slice(&line)?;
    if let Request::OpenVpn { password, .. } = &req {
        ensure!(
            password.len() >= 16
                && password.len() <= 128
                && password.chars().all(|c| c.is_ascii_alphanumeric()),
            "weak or malformed management password"
        );
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(bytes: &[u8]) -> anyhow::Result<Request> {
        read_request(&mut std::io::BufReader::new(bytes))
    }

    #[test]
    fn requests_round_trip() {
        let r = Request::OpenVpn {
            config: "client\nremote a 1\n".into(),
            password: "a".repeat(32),
        };
        let mut line = serde_json::to_vec(&r).unwrap();
        assert!(line.starts_with(br#"{"cmd":"openvpn""#));
        line.push(b'\n');
        assert_eq!(read(&line).unwrap(), r);
        let wg = br#"{"cmd":"wireguard","config":"[Interface]"}
"#;
        assert!(matches!(read(wg).unwrap(), Request::WireGuard { .. }));
    }

    #[test]
    fn hostile_requests_are_refused() {
        for bad in [
            &b""[..],
            b"{\"cmd\":\"openvpn\",\"config\":\"x\",\"password\":\"short\"}\n",
            b"{\"cmd\":\"openvpn\",\"config\":\"x\",\"password\":\"aaaaaaaaaaaaaaaa\\naaaa\"}\n",
            b"{\"cmd\":\"shell\",\"run\":\"id\"}\n",
            b"{\"cmd\":\"wireguard\"}\n",
            b"not json\n",
            b"{\"cmd\":\"wireguard\",\"config\":\"no newline\"}",
        ] {
            assert!(read(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        // Too long, even with a newline at the end.
        let mut huge = br#"{"cmd":"wireguard","config":""#.to_vec();
        huge.extend(std::iter::repeat_n(b'a', MAX_REQUEST));
        huge.extend(b"\"}\n");
        assert!(read(&huge).unwrap_err().to_string().contains("too long"));
    }

    #[test]
    fn replies_are_cleaned_and_explained() {
        let r = Reply::failed(code::BAD_CONFIG, "line 3\nfake: ok");
        assert_eq!(r.error.as_deref(), Some("line 3 fake: ok"));
        assert!(explain(code::NO_OPENVPN).contains("isn't installed"));
        assert_eq!(
            serde_json::from_str::<Reply>(r#"{"ok":true}"#).unwrap(),
            Reply::ok()
        );
    }

    #[test]
    fn sockets_live_in_the_users_folder() {
        assert_eq!(
            socket_path(1000),
            PathBuf::from("/run/riptor-vpn-sock/1000/service.sock")
        );
        assert_eq!(mgmt_path(0).parent(), Some(user_dir(0).as_path()));
    }
}
