//! Controls a running `riptord`.

#[cfg(not(unix))]
fn main() {
    eprintln!("riptor-cli runs on Linux. On Windows, use the Riptor app.");
    std::process::exit(1);
}

#[cfg(unix)]
fn main() {
    if let Err(e) = unix::run() {
        eprintln!("riptor-cli: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(unix)]
mod unix {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;

    use anyhow::{bail, Context};
    use riptor_daemon::cli::{self, Parsed};
    use riptor_daemon::{Request, Response};

    fn rate(bps: u64) -> String {
        match bps {
            0 => "-".into(),
            b if b < 1024 * 1024 => format!("{:.0} KiB/s", b as f64 / 1024.0),
            b => format!("{:.1} MiB/s", b as f64 / 1024.0 / 1024.0),
        }
    }

    fn print(req: &Request, data: &serde_json::Value) {
        match req {
            Request::List => {
                let list = data.as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    println!("No torrents.");
                }
                println!(
                    "{:<10} {:<12} {:<10} {:>6} {:>11} {:>11}  NAME",
                    "ID", "STATE", "ORDER", "DONE", "DOWN", "UP"
                );
                for t in list {
                    let s = |k: &str| t[k].as_str().unwrap_or("").to_string();
                    let n = |k: &str| t[k].as_u64().unwrap_or(0);
                    println!(
                        "{:<10} {:<12} {:<10} {:>5.1}% {:>11} {:>11}  {}",
                        s("id").chars().take(10).collect::<String>(),
                        s("state"),
                        s("piece_order"),
                        t["progress"].as_f64().unwrap_or(0.0) * 100.0,
                        rate(n("dl_rate")),
                        rate(n("ul_rate")),
                        s("name")
                    );
                }
            }
            Request::Stats => {
                println!("network   {}", data["network"].as_str().unwrap_or("?"));
                println!("down      {}", rate(data["dl_rate"].as_u64().unwrap_or(0)));
                println!("up        {}", rate(data["ul_rate"].as_u64().unwrap_or(0)));
                if let Some(p) = data["listen_port"].as_u64() {
                    println!("port      {p}");
                }
            }
            Request::Add { .. } => println!("added {}", data["id"].as_str().unwrap_or("")),
            Request::VpnStatus
            | Request::VpnConnect { .. }
            | Request::VpnDisconnect
            | Request::VpnSet { .. } => print_vpn(data),
            Request::VpnProfiles => {
                let list = data.as_array().cloned().unwrap_or_default();
                if list.is_empty() {
                    println!("No VPN profiles. Add one with riptor-cli vpn import FILE.");
                    return;
                }
                println!("{:<16}  {:<9}  {:<9}  NAME", "ID", "KIND", "SIGN-IN");
                for p in list {
                    println!(
                        "{:<16}  {:<9}  {:<9}  {}",
                        p["id"].as_str().unwrap_or(""),
                        p["kind"].as_str().unwrap_or(""),
                        sign_in(&p),
                        p["name"].as_str().unwrap_or("")
                    );
                }
            }
            Request::VpnImport { .. } => {
                let id = data["id"].as_str().unwrap_or("");
                println!("imported {id} ({})", data["name"].as_str().unwrap_or(""));
                if let Some(removed) = data["removed"].as_array().filter(|r| !r.is_empty()) {
                    let names: Vec<&str> = removed.iter().filter_map(|r| r.as_str()).collect();
                    println!("removed from the profile: {}", names.join(", "));
                }
                if sign_in(data) == "needed" {
                    println!("it signs in: riptor-cli vpn login {id} --username NAME");
                }
            }
            _ => println!("ok"),
        }
    }

    fn sign_in(p: &serde_json::Value) -> &'static str {
        match (
            p["needs_credentials"].as_bool().unwrap_or(false),
            p["has_credentials"].as_bool().unwrap_or(false),
        ) {
            (false, _) => "-",
            (true, true) => "saved",
            (true, false) => "needed",
        }
    }

    fn on(v: &serde_json::Value) -> &'static str {
        if v.as_bool().unwrap_or(false) {
            "on"
        } else {
            "off"
        }
    }

    fn print_vpn(data: &serde_json::Value) {
        let s = &data["status"];
        let text = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
        let state = match s["phase"].as_str().unwrap_or("") {
            "connected" => format!("connected ({})", text(&s["local_ip"])),
            "connecting" => "connecting".into(),
            "reconnecting" => "reconnecting".into(),
            "error" => "failed".into(),
            _ => "disconnected".into(),
        };
        println!("vpn              {state}");
        if let Some(name) = s["profile_name"].as_str() {
            println!("profile          {name}");
        }
        if let Some(m) = s["message"].as_str() {
            println!("message          {m}");
        }
        if let Some(p) = s["forwarded_port"].as_u64() {
            println!("forwarded port   {p}");
        }
        let held = if data["held"].as_bool().unwrap_or(false)
            && !matches!(data["network"]["mode"].as_str(), Some("vpn"))
        {
            " (torrents are held)"
        } else {
            ""
        };
        println!("kill switch      {}{held}", on(&data["kill_switch"]));
        println!("auto-connect     {}", on(&data["prefs"]["auto_connect"]));
        println!("port forwarding  {}", on(&data["prefs"]["port_forwarding"]));
    }

    /// From stdin, so it never shows in `ps`; not echoed when that's a terminal.
    fn read_password() -> anyhow::Result<String> {
        use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions};
        use std::io::IsTerminal;
        let stdin = std::io::stdin();
        let saved = if stdin.is_terminal() {
            eprint!("OpenVPN password: ");
            let t = tcgetattr(&stdin)?;
            let mut quiet = t.clone();
            quiet.local_modes.remove(LocalModes::ECHO);
            tcsetattr(&stdin, OptionalActions::Now, &quiet)?;
            Some(t)
        } else {
            None
        };
        let mut line = String::new();
        let read = stdin.lock().take(4096).read_line(&mut line);
        if let Some(t) = saved {
            let _ = tcsetattr(&stdin, OptionalActions::Now, &t);
            eprintln!();
        }
        read?;
        let password = line.trim_end_matches(['\n', '\r']).to_string();
        anyhow::ensure!(!password.is_empty(), "no password given");
        Ok(password)
    }

    pub fn run() -> anyhow::Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut req = match cli::parse(&args, &std::env::current_dir()?)? {
            Parsed::Run(req) => req,
            Parsed::Help(text) => {
                println!("{text}");
                return Ok(());
            }
        };
        if let Request::VpnLogin { password, .. } = &mut req {
            *password = read_password()?;
        }
        let sock: PathBuf = riptor_daemon::socket_path();
        let mut stream = UnixStream::connect(&sock).with_context(|| {
            format!("can't reach riptord at {} (is it running?)", sock.display())
        })?;
        let mut line = serde_json::to_vec(&req)?;
        line.push(b'\n');
        stream.write_all(&line)?;
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply)?;
        let resp: Response = serde_json::from_str(&reply).context("riptord sent a bad reply")?;
        if !resp.ok {
            bail!("{}", resp.error.unwrap_or_else(|| "failed".into()));
        }
        print(&req, &resp.data);
        Ok(())
    }
}
