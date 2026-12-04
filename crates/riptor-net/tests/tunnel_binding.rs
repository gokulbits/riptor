//! Every tunnel connection goes through `TunnelEnd`; binding by address alone leaks on Linux.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// Lines in Riptor's sources containing any of `needles`, outside `allowed`.
fn offenders(needles: &[String], allowed: &Path) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["crates", "src-tauri/src"] {
        sources(&root.join(dir), &mut files);
    }
    assert!(files.len() > 50, "found only {} sources", files.len());
    let mut found = Vec::new();
    for f in &files {
        if f.ends_with(allowed) || f.components().any(|c| c.as_os_str() == "target") {
            continue;
        }
        let text = std::fs::read_to_string(f).unwrap();
        for (n, line) in text.lines().enumerate() {
            if needles.iter().any(|w| line.contains(w.as_str())) {
                found.push(format!("{}:{}", f.display(), n + 1));
            }
        }
    }
    found
}

#[test]
fn nothing_binds_to_the_tunnel_by_address_alone() {
    // Split so this file doesn't match itself.
    let needle = [".local_", "address("].concat();
    let found = offenders(
        &[needle],
        &Path::new("riptor-net").join("src").join("tunnel.rs"),
    );
    assert!(
        found.is_empty(),
        "use riptor_net::TunnelEnd::http instead of local_address: {found:?}"
    );
}

#[test]
fn no_http_client_uses_a_system_proxy() {
    let needles = [
        ["Client::", "builder("].concat(),
        ["Client::", "new("].concat(),
        ["ClientBuilder::", "new("].concat(),
    ];
    let found = offenders(
        &needles,
        &Path::new("riptor-net").join("src").join("lib.rs"),
    );
    assert!(
        found.is_empty(),
        "start HTTP clients with riptor_net::http(): {found:?}"
    );
}
