//! Headless mode: `riptord` runs the engine; `riptor-cli` talks to it over a private Unix socket.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::{bail, ensure};
use riptor_core::PieceOrder;
use serde::{Deserialize, Serialize};

pub mod cli;
pub mod env;
#[cfg(unix)]
pub mod vpn;

/// One request per line; longer lines are refused.
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    List,
    Stats,
    Add {
        /// A magnet link, an http(s) .torrent link or a .torrent file path.
        source: String,
        dir: Option<PathBuf>,
        category: Option<String>,
        paused: bool,
    },
    Stop {
        ids: Vec<String>,
    },
    Start {
        ids: Vec<String>,
    },
    Remove {
        ids: Vec<String>,
        delete_files: bool,
    },
    Order {
        ids: Vec<String>,
        order: PieceOrder,
    },
    VpnStatus,
    VpnProfiles,
    /// A profile file, read by the daemon.
    VpnImport {
        file: PathBuf,
        name: Option<String>,
    },
    /// The OpenVPN username and password a profile signs in with.
    VpnLogin {
        profile: String,
        username: String,
        password: String,
    },
    /// The profile used last, or the only one ready, when none is named.
    VpnConnect {
        profile: Option<String>,
    },
    VpnDisconnect,
    VpnRemove {
        profile: String,
    },
    VpnSet {
        auto_connect: Option<bool>,
        port_forwarding: Option<bool>,
        kill_switch: Option<bool>,
    },
    Shutdown,
}

/// The daemon reads no more of a VPN profile file than a profile may hold.
pub const MAX_PROFILE_FILE: u64 = riptor_vpn::ovpn::MAX_PROFILE_BYTES as u64;

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
}

impl Response {
    pub fn ok(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            data,
        }
    }

    pub fn err(e: &anyhow::Error) -> Self {
        Self {
            ok: false,
            error: Some(format!("{e:#}")),
            data: serde_json::Value::Null,
        }
    }
}

/// `all`, full info hashes, or unique prefixes of at least 6 characters.
pub fn resolve_ids(known: &[String], wanted: &[String]) -> anyhow::Result<Vec<String>> {
    ensure!(!wanted.is_empty(), "name at least one torrent, or all");
    if wanted.iter().any(|w| w == "all") {
        return Ok(known.to_vec());
    }
    let mut out = Vec::new();
    for w in wanted {
        let w = w.to_ascii_lowercase();
        ensure!(
            w.len() >= 6 && w.chars().all(|c| c.is_ascii_hexdigit()),
            "{w}: use at least 6 characters of the info hash"
        );
        let hits: Vec<&String> = known.iter().filter(|k| k.starts_with(&w)).collect();
        match hits.as_slice() {
            [one] => out.push((*one).clone()),
            [] => bail!("no torrent matches {w}"),
            _ => bail!("{w} matches more than one torrent; use more characters"),
        }
    }
    out.dedup();
    Ok(out)
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Separate from the desktop app's data, so both can be installed.
pub fn default_data_dir() -> anyhow::Result<PathBuf> {
    let base = env_dir("XDG_DATA_HOME")
        .or_else(|| env_dir("HOME").map(|h| h.join(".local").join("share")))
        .ok_or_else(|| anyhow::anyhow!("set HOME or pass --data-dir"))?;
    Ok(base.join("riptor-headless"))
}

#[cfg(unix)]
pub fn socket_dir() -> PathBuf {
    // Containers set this so `docker exec` finds the socket whichever user it runs as.
    if let Some(d) = env_dir("RIPTOR_SOCKET_DIR") {
        return d;
    }
    match env_dir("XDG_RUNTIME_DIR") {
        Some(d) => d.join("riptor"),
        None => std::env::temp_dir().join(format!("riptor-{}", rustix::process::getuid().as_raw())),
    }
}

#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    socket_dir().join("control.sock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        let r = Request::Add {
            source: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            dir: None,
            category: Some("Linux".into()),
            paused: true,
        };
        let line = serde_json::to_string(&r).unwrap();
        assert!(line.starts_with("{\"cmd\":\"add\""));
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        assert!(serde_json::from_str::<Request>("{\"cmd\":\"rm -rf\"}").is_err());
    }

    #[test]
    fn order_requests_use_the_engine_names() {
        let r = Request::Order {
            ids: vec!["abcdef".into()],
            order: PieceOrder::Rarest,
        };
        let line = serde_json::to_string(&r).unwrap();
        assert_eq!(line, r#"{"cmd":"order","ids":["abcdef"],"order":"rarest"}"#);
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        assert!(
            serde_json::from_str::<Request>(r#"{"cmd":"order","ids":[],"order":"random"}"#)
                .is_err()
        );
    }

    #[test]
    fn ids_resolve_by_unique_prefix() {
        let known = vec![
            "abcdef0001".to_string(),
            "abcdef0002".to_string(),
            "123456ff".to_string(),
        ];
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(resolve_ids(&known, &w(&["all"])).unwrap(), known);
        assert_eq!(
            resolve_ids(&known, &w(&["123456"])).unwrap(),
            w(&["123456ff"])
        );
        assert_eq!(
            resolve_ids(&known, &w(&["ABCDEF0002"])).unwrap(),
            w(&["abcdef0002"])
        );
        assert!(resolve_ids(&known, &w(&["abcdef"])).is_err(), "ambiguous");
        assert!(resolve_ids(&known, &w(&["abc"])).is_err(), "too short");
        assert!(resolve_ids(&known, &w(&["zzzzzz"])).is_err());
        assert!(resolve_ids(&known, &[]).is_err());
    }
}
