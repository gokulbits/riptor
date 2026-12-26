//! Headless Riptor: the engine without a window, controlled with `riptor-cli`.

#[cfg(not(unix))]
fn main() {
    eprintln!("riptord runs on Linux. On Windows, use the Riptor app.");
    std::process::exit(1);
}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    riptor_core::limit_arenas();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(unix::run())
}

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{bail, ensure, Context};
    use riptor_core::{AddParams, Engine, EngineConfig, Settings, Source};
    use riptor_daemon::{resolve_ids, Request, Response, MAX_LINE};
    use riptor_services::vpn::{find_profile, Phase, ProfileView, VpnManager};
    use riptor_vpn::profiles::ProfileStore;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tracing::{info, warn};

    fn args() -> anyhow::Result<PathBuf> {
        let mut it = std::env::args().skip(1);
        let mut data = None;
        while let Some(a) = it.next() {
            match a.as_str() {
                "--data-dir" => {
                    data = Some(PathBuf::from(
                        it.next().context("--data-dir needs a folder")?,
                    ))
                }
                "-h" | "--help" => {
                    println!("riptord [--data-dir FOLDER]\nControl it with riptor-cli.");
                    std::process::exit(0);
                }
                other => bail!("unknown option {other}"),
            }
        }
        let dir = match data {
            Some(d) => d,
            None => riptor_daemon::default_data_dir()?,
        };
        ensure!(dir.is_absolute(), "--data-dir must be an absolute path");
        Ok(dir)
    }

    /// A folder only we can enter, never a link someone planted.
    fn private_dir(dir: &Path) -> anyhow::Result<()> {
        match std::fs::symlink_metadata(dir) {
            Ok(m) => {
                ensure!(
                    m.is_dir() && !m.file_type().is_symlink(),
                    "{} is not a plain folder",
                    dir.display()
                );
                ensure!(
                    m.uid() == rustix::process::getuid().as_raw(),
                    "{} belongs to another user",
                    dir.display()
                );
            }
            Err(_) => std::fs::create_dir_all(dir)?,
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    async fn from_env(engine: &Engine, data_dir: &Path) -> anyhow::Result<()> {
        let get = |k: &str| std::env::var(k).ok();
        let mut s = engine.settings();
        riptor_daemon::env::apply(&mut s, get)?;
        if s != engine.settings() {
            engine
                .update_settings(s)
                .await
                .context("settings from the environment")?;
        }
        if let Some(p) = riptor_daemon::env::password(get)? {
            riptor_webapi::set_password(data_dir, &p).context("RIPTOR_WEBUI_PASSWORD")?;
            info!("remote control password set from the environment");
        } else if engine.settings().web_ui.enabled && !riptor_webapi::has_password(data_dir) {
            // Shown once, so a fresh container can be signed in to; it stays until changed.
            // Straight to stderr, so it never lands in the log remote clients can read.
            let p = riptor_webapi::new_password();
            riptor_webapi::set_password(data_dir, &p)?;
            eprintln!(
                "riptord: remote control had no password, so Riptor made one: {p} (user {}). Set RIPTOR_WEBUI_PASSWORD to choose your own",
                engine.settings().web_ui.username
            );
        }
        Ok(())
    }

    /// Written before the engine starts, so it starts held instead of leaking until the
    /// rest of the environment is applied.
    fn kill_switch_first(data_dir: &Path) -> anyhow::Result<()> {
        let Some(on) = riptor_daemon::env::kill_switch(|k| std::env::var(k).ok())? else {
            return Ok(());
        };
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join("settings.json");
        let mut s: Settings = riptor_core::state_file::load(&path)?;
        s.migrate();
        if s.validate().is_err() {
            s = Settings::default();
        }
        if s.vpn_required != on {
            s.vpn_required = on;
            riptor_core::state_file::save(&path, &s)?;
        }
        Ok(())
    }

    fn start_vpn(engine: &Arc<Engine>, data_dir: &Path) -> anyhow::Result<Arc<VpnManager>> {
        // Profiles can hold private keys inline.
        let dir = data_dir.join("vpn");
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let store = ProfileStore::with_secret_file(data_dir)?;
        let vpn = VpnManager::new(
            engine.clone(),
            data_dir,
            store,
            riptor_daemon::vpn::Service::default(),
            riptor_daemon::vpn::log_status(),
        )?;
        if let Some(env) = riptor_daemon::env::vpn(|k| std::env::var(k).ok())? {
            riptor_daemon::vpn::import_from_env(&vpn, data_dir, &env)?;
        }
        Ok(vpn)
    }

    pub async fn run() -> anyhow::Result<()> {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info,librqbit=warn".into()),
            )
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(riptor_services::logs::Capture)
            .init();
        let data_dir = args()?;
        kill_switch_first(&data_dir)?;
        // Falls back to the built-in key where there is no keyring (most servers).
        riptor_core::history::use_os_key();
        let engine = Engine::start(EngineConfig {
            data_dir: data_dir.clone(),
        })
        .await?;
        from_env(&engine, &data_dir).await?;
        let vpn = start_vpn(&engine, &data_dir)?;
        if engine.kill_switch_on() {
            info!("the kill switch is on: torrents are held until the VPN connects");
        }
        tokio::spawn(vpn.clone().auto_connect());
        // Whether the tunnel should be up: auto-connect, then whatever riptor-cli last asked.
        let wanted = Arc::new(AtomicBool::new(vpn.prefs().auto_connect));
        tokio::spawn(riptor_daemon::vpn::keep_up(vpn.clone(), wanted.clone()));

        let dir = riptor_daemon::socket_dir();
        private_dir(&dir)?;
        let sock = riptor_daemon::socket_path();
        if sock.exists() {
            ensure!(
                UnixStream::connect(&sock).await.is_err(),
                "riptord is already running"
            );
            std::fs::remove_file(&sock)?;
        }
        let listener = UnixListener::bind(&sock)?;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
        info!(
            "riptord ready; data in {}, control at {}",
            data_dir.display(),
            sock.display()
        );

        // Search and RSS, for remote control and the web interface.
        let hub = Arc::new(riptor_services::Hub::default());
        match riptor_core::input::http_client()
            .and_then(|http| riptor_search::SearchManager::new(&data_dir, http))
        {
            Ok(s) => {
                hub.set_search(s.clone());
                tokio::spawn(async move { s.refresh_plugins().await });
            }
            Err(e) => warn!("search couldn't start: {e:#}"),
        }
        let feeds = Arc::new(riptor_rss::Rss::open(&data_dir));
        hub.set_rss(feeds.clone());
        riptor_services::rss::spawn(engine.clone(), feeds, Arc::new(|| {}));

        // Remote control (qBittorrent Web API), when turned on in the settings.
        tokio::spawn(riptor_webapi::supervise(
            engine.clone(),
            hub,
            data_dir.clone(),
            Default::default(),
        ));
        let (stop_tx, mut stop_rx) = tokio::sync::mpsc::channel::<()>(1);
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let vpn = (vpn.clone(), wanted.clone());
                    let (engine, stop_tx) = (engine.clone(), stop_tx.clone());
                    tokio::spawn(async move {
                        if let Err(e) = serve(stream, &engine, &vpn, &stop_tx).await {
                            warn!("control connection: {e:#}");
                        }
                    });
                }
                _ = stop_rx.recv() => break,
                _ = tokio::signal::ctrl_c() => break,
                _ = term.recv() => break,
            }
        }
        info!("shutting down");
        let _ = std::fs::remove_file(&sock);
        if tokio::time::timeout(Duration::from_secs(5), vpn.shutdown())
            .await
            .is_err()
        {
            warn!("VPN disconnect timed out");
        }
        engine.shutdown().await?;
        Ok(())
    }

    async fn serve(
        stream: UnixStream,
        engine: &Arc<Engine>,
        vpn: &Vpn,
        stop: &tokio::sync::mpsc::Sender<()>,
    ) -> anyhow::Result<()> {
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r.take(MAX_LINE as u64 * 16)).lines();
        while let Some(line) = lines.next_line().await? {
            ensure!(line.len() <= MAX_LINE, "request too long");
            let resp = match serde_json::from_str::<Request>(&line) {
                Ok(Request::Shutdown) => {
                    let _ = stop.send(()).await;
                    Response::ok(serde_json::Value::Null)
                }
                Ok(req) => match handle(engine, vpn, req).await {
                    Ok(v) => Response::ok(v),
                    Err(e) => Response::err(&e),
                },
                Err(e) => Response::err(&anyhow::anyhow!("bad request: {e}")),
            };
            let mut out = serde_json::to_vec(&resp)?;
            out.push(b'\n');
            w.write_all(&out).await?;
        }
        Ok(())
    }

    fn known(engine: &Engine) -> Vec<String> {
        engine.snapshot().0.into_iter().map(|t| t.id).collect()
    }

    fn vpn_status(engine: &Engine, vpn: &VpnManager) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::json!({
            "status": vpn.status(),
            "prefs": vpn.prefs(),
            "kill_switch": engine.settings().vpn_required,
            "held": engine.kill_switch_on(),
            "network": engine.network(),
        }))
    }

    /// The manager, and whether the tunnel should stay up.
    type Vpn = (Arc<VpnManager>, Arc<AtomicBool>);

    async fn handle_vpn(
        engine: &Arc<Engine>,
        (vpn, wanted): &Vpn,
        req: Request,
    ) -> anyhow::Result<serde_json::Value> {
        let profile = |wanted: &str| find_profile(&vpn.store().list(), wanted);
        Ok(match req {
            Request::VpnStatus => vpn_status(engine, vpn)?,
            Request::VpnProfiles => serde_json::to_value(vpn.profiles())?,
            Request::VpnImport { file, name } => {
                ensure!(file.is_absolute(), "give the profile's full path");
                let (stem, bytes) = riptor_vpn::profiles::read_profile_file(&file)?;
                let p = vpn
                    .store()
                    .import(name.as_deref().unwrap_or(&stem), &bytes)?;
                serde_json::to_value(ProfileView::new(vpn.store(), p))?
            }
            Request::VpnLogin {
                profile: name,
                username,
                password,
            } => {
                let password = zeroize::Zeroizing::new(password);
                let p = profile(&name)?;
                vpn.store().set_credentials(&p.id, &username, &password)?;
                serde_json::Value::Null
            }
            Request::VpnConnect { profile: name } => {
                let id = match name {
                    Some(w) => profile(&w)?.id,
                    None => vpn.default_profile().context(
                        "name the profile to connect; riptor-cli vpn profiles lists them",
                    )?,
                };
                wanted.store(true, Ordering::SeqCst);
                vpn.connect(&id).await?;
                let s = riptor_daemon::vpn::settle(vpn, Duration::from_secs(130)).await;
                ensure!(
                    !matches!(s.phase, Phase::Error),
                    "{}",
                    s.message.unwrap_or_else(|| "the VPN didn't connect".into())
                );
                vpn_status(engine, vpn)?
            }
            Request::VpnDisconnect => {
                wanted.store(false, Ordering::SeqCst);
                vpn.disconnect().await;
                vpn_status(engine, vpn)?
            }
            Request::VpnRemove { profile: name } => {
                let id = profile(&name)?.id;
                if vpn.status().profile_id.as_deref() == Some(id.as_str()) {
                    wanted.store(false, Ordering::SeqCst);
                }
                vpn.delete(&id).await?;
                serde_json::Value::Null
            }
            Request::VpnSet {
                auto_connect,
                port_forwarding,
                kill_switch,
            } => {
                let mut p = vpn.prefs();
                if let Some(on) = auto_connect {
                    p.auto_connect = on;
                }
                if let Some(on) = port_forwarding {
                    p.port_forwarding = on;
                }
                vpn.set_prefs(p)?;
                if let Some(on) = kill_switch {
                    let mut s = engine.settings();
                    s.vpn_required = on;
                    engine.update_settings(s).await?;
                }
                vpn_status(engine, vpn)?
            }
            _ => unreachable!("only VPN requests come here"),
        })
    }

    async fn handle(
        engine: &Arc<Engine>,
        vpn: &Vpn,
        req: Request,
    ) -> anyhow::Result<serde_json::Value> {
        Ok(match req {
            Request::List => serde_json::to_value(engine.snapshot().0)?,
            Request::Stats => serde_json::to_value(engine.snapshot().1)?,
            Request::Add {
                source,
                dir,
                category,
                paused,
            } => {
                let source = source.trim().to_string();
                let src = if source.starts_with("magnet:") {
                    Source::Magnet(source)
                } else if source.starts_with("http://") || source.starts_with("https://") {
                    Source::Url(source)
                } else {
                    let p = PathBuf::from(&source);
                    ensure!(p.is_absolute(), "give the .torrent file's full path");
                    Source::File(p)
                };
                let id = engine
                    .add_direct(
                        src,
                        AddParams {
                            save_path: dir,
                            category,
                            start_paused: paused,
                            ..Default::default()
                        },
                    )
                    .await?;
                serde_json::json!({ "id": id })
            }
            Request::Stop { ids } => {
                engine.stop(&resolve_ids(&known(engine), &ids)?).await?;
                serde_json::Value::Null
            }
            Request::Start { ids } => {
                engine.resume(&resolve_ids(&known(engine), &ids)?)?;
                serde_json::Value::Null
            }
            Request::Remove { ids, delete_files } => {
                ensure!(
                    !ids.iter().any(|i| i == "all"),
                    "remove torrents one by one"
                );
                engine
                    .remove(&resolve_ids(&known(engine), &ids)?, delete_files)
                    .await?;
                serde_json::Value::Null
            }
            Request::Order { ids, order } => {
                engine.set_piece_order(&resolve_ids(&known(engine), &ids)?, order)?;
                serde_json::Value::Null
            }
            req @ (Request::VpnStatus
            | Request::VpnProfiles
            | Request::VpnImport { .. }
            | Request::VpnLogin { .. }
            | Request::VpnConnect { .. }
            | Request::VpnDisconnect
            | Request::VpnRemove { .. }
            | Request::VpnSet { .. }) => handle_vpn(engine, vpn, req).await?,
            Request::Shutdown => serde_json::Value::Null,
        })
    }
}
