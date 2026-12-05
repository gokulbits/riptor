//! What peers and trackers are told about this client.

use librqbit_core::{hash_id::Id20, peer_id::generate_peer_id};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The peer ID prefix's client code ("-RP0240-" for 0.2.4).
pub const CLIENT_CODE: [u8; 2] = *b"RP";

/// The name sent in the extended handshake and to HTTP trackers; empty sends none.
pub fn client_name(anonymous: bool) -> String {
    if anonymous {
        String::new()
    } else {
        format!("Riptor {VERSION}")
    }
}

/// A peer ID for one session: Riptor's prefix, or in anonymous mode one that names no client.
pub fn peer_id(anonymous: bool) -> Id20 {
    if anonymous {
        anonymous_peer_id()
    } else {
        generate_peer_id(&fingerprint(VERSION))
    }
}

/// True for IDs shaped like "-XY1234-…", which name their client.
pub fn names_a_client(id: &Id20) -> bool {
    id.0[0] == b'-' && id.0[7] == b'-'
}

fn fingerprint(version: &str) -> [u8; 8] {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut parts = version
        .split(['.', '-', '+'])
        .map(|p| p.parse::<usize>().unwrap_or(0));
    let [a, b] = CLIENT_CODE;
    let mut f = [b'-', a, b, b'0', b'0', b'0', b'0', b'-'];
    for slot in &mut f[3..6] {
        let n = parts.next().unwrap_or(0);
        *slot = DIGITS[n.min(DIGITS.len() - 1)];
    }
    f
}

fn anonymous_peer_id() -> Id20 {
    let mut bytes = [0u8; 20];
    if getrandom::fill(&mut bytes).is_err() {
        // librqbit's own generator randomizes everything after the 8 bytes it's given.
        let a = generate_peer_id(&[0; 8]).0;
        let b = generate_peer_id(&[0; 8]).0;
        bytes[..12].copy_from_slice(&a[8..]);
        bytes[12..].copy_from_slice(&b[12..]);
    }
    // Never "-…": that shape is read as a client and version.
    if bytes[0] == b'-' {
        bytes[0] = b'0';
    }
    Id20::new(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit_core::peer_id::{try_decode_peer_id, AzureusStyleKind, PeerId};

    #[test]
    fn the_peer_id_names_riptor_and_its_version() {
        assert_eq!(&fingerprint("0.2.4"), b"-RP0240-");
        assert_eq!(&fingerprint("1.12.3"), b"-RP1C30-");
        assert_eq!(&fingerprint("0.99.0"), b"-RP0z00-");
        assert_eq!(&fingerprint("2.0.0-beta.1"), b"-RP2000-");
        let id = peer_id(false);
        assert_eq!(&id.0[..8], &fingerprint(VERSION));
        let Some(PeerId::AzureusStyle(a)) = try_decode_peer_id(id) else {
            panic!("not decodable");
        };
        assert!(matches!(a.kind, AzureusStyleKind::Other(c) if c == CLIENT_CODE));
        assert_ne!(peer_id(false), id, "the rest is random");
        assert_eq!(client_name(false), format!("Riptor {VERSION}"));
    }

    #[test]
    fn anonymous_mode_names_no_client() {
        assert_eq!(client_name(true), "");
        for _ in 0..1000 {
            let id = peer_id(true);
            assert!(!names_a_client(&id));
            assert!(try_decode_peer_id(id).is_none());
        }
        assert_ne!(peer_id(true), peer_id(true));
    }
}
