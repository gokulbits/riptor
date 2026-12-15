//! Saved profiles: sanitized config on disk, secrets in the OS credential store (or, headless,
//! an owner-only file). They only meet in [`ProfileStore::materialize`], right before connecting.

use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context};
use serde::{Deserialize, Serialize};

use crate::{ovpn, wg};

const SERVICE: &str = "Riptor";
const PRIVATE_KEY_SLOT: &str = "{{riptor:private-key}}";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    OpenVpn,
    WireGuard,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// Secrets replaced by slots.
    pub config: String,
    pub needs_credentials: bool,
    pub servers: Vec<String>,
    pub removed: Vec<String>,
    /// From WireGuard profiles; never applied to the system.
    #[serde(default)]
    pub dns: Vec<std::net::IpAddr>,
    pub created: u64,
}

impl Profile {
    pub fn app_only_supported(&self) -> bool {
        match self.kind {
            Kind::OpenVpn => true,
            Kind::WireGuard => wg::app_only_supported(),
        }
    }
}

fn entry(id: &str, what: &str) -> anyhow::Result<keyring::Entry> {
    Ok(keyring::Entry::new(SERVICE, &format!("vpn:{id}:{what}"))?)
}

/// Longest secrets file read; a few profiles' keys take a few KiB.
const MAX_SECRETS_FILE: u64 = 1024 * 1024;

type SecretMap = std::collections::BTreeMap<String, String>;

/// The OS credential store, or an owner-only file where there is none.
enum Secrets {
    Keyring,
    File {
        path: PathBuf,
        lock: std::sync::Mutex<()>,
    },
}

fn read_secret_file(path: &Path) -> anyhow::Result<SecretMap> {
    use std::io::Read;
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SecretMap::new()),
        Err(e) => return Err(e.into()),
    };
    let mut text = Vec::new();
    f.take(MAX_SECRETS_FILE + 1).read_to_end(&mut text)?;
    ensure!(
        text.len() as u64 <= MAX_SECRETS_FILE,
        "{} is too large",
        path.display()
    );
    serde_json::from_slice(&text).with_context(|| format!("{} is damaged", path.display()))
}

fn write_secret_file(path: &Path, map: &SecretMap) -> anyhow::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(map)?)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Secrets {
    fn set(&self, id: &str, what: &str, value: &str) -> anyhow::Result<()> {
        match self {
            Self::Keyring => entry(id, what)?
                .set_password(value)
                .map_err(|e| anyhow::anyhow!("could not save to the system credential store: {e}")),
            Self::File { path, lock } => {
                let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut map = read_secret_file(path)?;
                map.insert(format!("vpn:{id}:{what}"), value.to_string());
                write_secret_file(path, &map)
                    .map_err(|e| anyhow::anyhow!("could not save to {}: {e}", path.display()))
            }
        }
    }

    fn get(&self, id: &str, what: &str) -> anyhow::Result<String> {
        match self {
            Self::Keyring => entry(id, what)?.get_password().map_err(|e| {
                anyhow::anyhow!("missing from the system credential store ({what}): {e}")
            }),
            Self::File { path, lock } => {
                let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                read_secret_file(path)?
                    .remove(&format!("vpn:{id}:{what}"))
                    .ok_or_else(|| anyhow::anyhow!("not saved yet ({what})"))
            }
        }
    }

    fn delete(&self, id: &str, whats: &[String]) {
        match self {
            Self::Keyring => {
                for what in whats {
                    if let Ok(e) = entry(id, what) {
                        let _ = e.delete_credential();
                    }
                }
            }
            Self::File { path, lock } => {
                let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Ok(mut map) = read_secret_file(path) {
                    let before = map.len();
                    for what in whats {
                        map.remove(&format!("vpn:{id}:{what}"));
                    }
                    if map.len() != before {
                        let _ = write_secret_file(path, &map);
                    }
                }
            }
        }
    }
}

/// A profile file's name (for the profile) and contents, read no further than a profile may be.
pub fn read_profile_file(path: &Path) -> anyhow::Result<(String, Vec<u8>)> {
    use std::io::Read;
    let file =
        std::fs::File::open(path).with_context(|| format!("can't open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a file",
        path.display()
    );
    // One byte over the limit so the parser rejects it.
    let mut bytes = Vec::new();
    file.take(ovpn::MAX_PROFILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "VPN".into());
    Ok((name, bytes))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct ProfileStore {
    dir: PathBuf,
    secrets: Secrets,
}

impl ProfileStore {
    /// Secrets in the OS credential store.
    pub fn new(data_dir: &Path) -> anyhow::Result<Self> {
        Self::open(data_dir, Secrets::Keyring)
    }

    /// Secrets in `<data>/vpn/secrets.json`, readable by its owner only, for servers and
    /// containers that have no credential store.
    pub fn with_secret_file(data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join("vpn").join("secrets.json");
        Self::open(
            data_dir,
            Secrets::File {
                path,
                lock: std::sync::Mutex::new(()),
            },
        )
    }

    fn open(data_dir: &Path, secrets: Secrets) -> anyhow::Result<Self> {
        let dir = data_dir.join("vpn").join("profiles");
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, secrets })
    }

    fn path(&self, id: &str) -> anyhow::Result<PathBuf> {
        ensure!(
            id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid profile id"
        );
        Ok(self.dir.join(format!("{id}.json")))
    }

    pub fn list(&self) -> Vec<Profile> {
        let mut v: Vec<Profile> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        v.sort_by_key(|p| p.created);
        v
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Profile> {
        let bytes = std::fs::read(self.path(id)?).context("unknown VPN profile")?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn import(&self, name: &str, bytes: &[u8]) -> anyhow::Result<Profile> {
        let name: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect::<String>()
            .trim()
            .to_string();
        ensure!(!name.is_empty(), "give the profile a name");
        let text = std::str::from_utf8(bytes).context("profile is not text")?;
        let id = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("{e}"))?;
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        };
        let profile = if text
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case("[interface]"))
        {
            let s = wg::sanitize(bytes)?;
            let mut config = String::new();
            let mut psk = 0;
            for line in s.config.lines() {
                if let Some(k) = line.strip_prefix("PrivateKey = ") {
                    self.secrets.set(&id, "wg-private-key", k)?;
                    config.push_str(&format!("PrivateKey = {PRIVATE_KEY_SLOT}\n"));
                } else if let Some(k) = line.strip_prefix("PresharedKey = ") {
                    self.secrets.set(&id, &format!("wg-psk-{psk}"), k)?;
                    config.push_str(&format!("PresharedKey = {{{{riptor:psk-{psk}}}}}\n"));
                    psk += 1;
                } else {
                    config.push_str(line);
                    config.push('\n');
                }
            }
            Profile {
                id: id.clone(),
                name,
                kind: Kind::WireGuard,
                config,
                needs_credentials: false,
                servers: s.endpoints,
                removed: vec![],
                dns: s.dns,
                created: now(),
            }
        } else {
            let s = ovpn::sanitize(bytes)?;
            Profile {
                id: id.clone(),
                name,
                kind: Kind::OpenVpn,
                config: s.config,
                needs_credentials: s.needs_credentials,
                servers: s
                    .remotes
                    .iter()
                    .map(|r| format!("{}:{}", r.host, r.port))
                    .collect(),
                removed: s.removed,
                dns: vec![],
                created: now(),
            }
        };
        let tmp = self.dir.join(format!("{id}.json.tmp"));
        std::fs::write(&tmp, serde_json::to_vec_pretty(&profile)?)?;
        std::fs::rename(tmp, self.path(&id)?)?;
        Ok(profile)
    }

    pub fn set_credentials(&self, id: &str, username: &str, password: &str) -> anyhow::Result<()> {
        let p = self.get(id)?;
        ensure!(
            p.kind == Kind::OpenVpn,
            "only OpenVPN profiles use a username and password"
        );
        ensure!(
            !username.is_empty() && username.len() <= 256,
            "enter a username"
        );
        ensure!(
            !password.is_empty() && password.len() <= 1024,
            "enter a password"
        );
        ensure!(
            crate::mgmt::credentials(username, password).is_some(),
            "username or password contains a line break"
        );
        self.secrets.set(id, "username", username)?;
        self.secrets.set(id, "password", password)
    }

    pub fn has_credentials(&self, id: &str) -> bool {
        self.secrets.get(id, "username").is_ok() && self.secrets.get(id, "password").is_ok()
    }

    pub fn credentials(&self, id: &str) -> anyhow::Result<(String, String)> {
        Ok((
            self.secrets.get(id, "username")?,
            self.secrets.get(id, "password")?,
        ))
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<()> {
        let p = self.get(id)?;
        let whats: Vec<String> = ["username", "password", "wg-private-key"]
            .into_iter()
            .map(String::from)
            .chain((0..16).map(|n| format!("wg-psk-{n}")))
            .collect();
        self.secrets.delete(id, &whats);
        std::fs::remove_file(self.path(&p.id)?)?;
        Ok(())
    }

    /// Includes secrets. Never stored.
    pub fn materialize(&self, id: &str) -> anyhow::Result<String> {
        let p = self.get(id)?;
        match p.kind {
            Kind::OpenVpn => {
                // The saved file could have been edited.
                let s = ovpn::sanitize(p.config.as_bytes())?;
                Ok(s.config)
            }
            Kind::WireGuard => {
                let mut out = String::new();
                for line in p.config.lines() {
                    if line.contains(PRIVATE_KEY_SLOT) {
                        out.push_str(&format!(
                            "PrivateKey = {}\n",
                            self.secrets.get(id, "wg-private-key")?
                        ));
                    } else if let Some(rest) = line.strip_prefix("PresharedKey = {{riptor:psk-") {
                        let n = rest.trim_end_matches("}}");
                        out.push_str(&format!(
                            "PresharedKey = {}\n",
                            self.secrets.get(id, &format!("wg-psk-{n}"))?
                        ));
                    } else {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                let s = wg::sanitize(out.as_bytes())?;
                if !wg::app_only_supported() {
                    bail!(
                        "WireGuard can't run app-only on this system yet; use an OpenVPN profile"
                    );
                }
                Ok(s.config)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVPN: &str = "client\ndev tun\nremote vpn.example 1194 udp\nauth-user-pass\nup /tmp/evil.sh\n<ca>\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n</ca>\n";

    #[test]
    fn import_list_materialize_delete() {
        let d = tempfile::tempdir().unwrap();
        let s = ProfileStore::new(d.path()).unwrap();
        let p = s.import("  Provider NL\u{7}  ", OVPN.as_bytes()).unwrap();
        assert_eq!(p.name, "Provider NL");
        assert_eq!(p.kind, Kind::OpenVpn);
        assert!(p.needs_credentials && p.app_only_supported());
        assert_eq!(p.removed, vec!["up"]);
        assert_eq!(s.list().len(), 1);
        let cfg = s.materialize(&p.id).unwrap();
        assert!(cfg.contains("route-nopull") && !cfg.contains("evil"));

        // A saved profile edited on disk to add a script is re-validated.
        let path = d.path().join("vpn/profiles").join(format!("{}.json", p.id));
        let mut saved: Profile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        saved.config.push_str("plugin /tmp/evil.so\n");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(!s.materialize(&p.id).unwrap().contains("evil.so"));

        s.delete(&p.id).unwrap();
        assert!(s.list().is_empty());
    }

    #[test]
    fn secret_file_keeps_secrets_out_of_profiles() {
        let d = tempfile::tempdir().unwrap();
        let s = ProfileStore::with_secret_file(d.path()).unwrap();
        let p = s.import("Provider", OVPN.as_bytes()).unwrap();
        assert!(!s.has_credentials(&p.id));
        s.set_credentials(&p.id, "user1", "hunter2-secret").unwrap();
        assert!(s.has_credentials(&p.id));
        assert_eq!(
            s.credentials(&p.id).unwrap(),
            ("user1".to_string(), "hunter2-secret".to_string())
        );
        let file = d.path().join("vpn/secrets.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner only");
        }
        let profile_json =
            std::fs::read_to_string(d.path().join("vpn/profiles").join(format!("{}.json", p.id)))
                .unwrap();
        assert!(!profile_json.contains("hunter2"));

        // A restart finds them again.
        let again = ProfileStore::with_secret_file(d.path()).unwrap();
        assert!(again.has_credentials(&p.id));

        s.delete(&p.id).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("hunter2"));
    }

    #[test]
    fn secret_file_holds_wireguard_keys() {
        let key = "yAnz5TF+lXXJte14tji3zlMNq+hd2rYUIgJBgB3fBmk=";
        let peer = "xTIBA5rboUvnH4htodjb6e697QjLERt1NAB4mZqp8Dg=";
        let conf = format!(
            "[Interface]\nPrivateKey = {key}\nAddress = 10.2.0.2/32\n\n[Peer]\nPublicKey = {peer}\nAllowedIPs = 0.0.0.0/0\nEndpoint = 192.0.2.1:51820\n"
        );
        let d = tempfile::tempdir().unwrap();
        let s = ProfileStore::with_secret_file(d.path()).unwrap();
        let p = s.import("wg", conf.as_bytes()).unwrap();
        assert!(!p.config.contains(key));
        assert!(std::fs::read_to_string(d.path().join("vpn/secrets.json"))
            .unwrap()
            .contains(key));
        if wg::app_only_supported() {
            assert!(s.materialize(&p.id).unwrap().contains(key));
        }
    }

    #[test]
    fn damaged_secret_file_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let s = ProfileStore::with_secret_file(d.path()).unwrap();
        let p = s.import("Provider", OVPN.as_bytes()).unwrap();
        std::fs::write(d.path().join("vpn/secrets.json"), b"{not json").unwrap();
        assert!(!s.has_credentials(&p.id));
        assert!(s.set_credentials(&p.id, "u", "p").is_err());
    }

    #[test]
    fn rejects_bad_ids_and_inputs() {
        let d = tempfile::tempdir().unwrap();
        let s = ProfileStore::new(d.path()).unwrap();
        assert!(s.get("../../etc/passwd").is_err());
        assert!(s.get("0123456789abcdeg").is_err());
        assert!(s.import("", OVPN.as_bytes()).is_err());
        assert!(s.import("x", b"plugin /evil\n").is_err());
        assert!(s.import("x", &[0xff, 0xfe]).is_err());
    }
}
