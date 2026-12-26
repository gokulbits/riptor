use std::{
    collections::{HashSet, VecDeque},
    net::{Ipv6Addr, SocketAddr},
    sync::{Arc, atomic::Ordering},
};

use dashmap::DashMap;
use librqbit_core::lengths::ValidPieceIndex;
use parking_lot::{Mutex, RwLock};

use crate::{
    Error,
    torrent_state::utils::{TimedExistence, atomic_inc},
    type_aliases::{BF, PeerHandle},
};

use self::stats::{AggregatePeerStats, AggregatePeerStatsAtomic};

use super::peer::{LivePeerState, Peer, PeerRx, PeerState, PeerTx};

pub mod stats;

// RIPTOR PATCH: peer lists are bounded; a long seed used to keep every peer it ever saw.
const MAX_KNOWN_PEERS: usize = 4096;
const MAX_SETTLED_PEERS: usize = 8192;

/// RIPTOR PATCH: addresses of peers we're done with, so they aren't dialled again. Oldest go first.
#[derive(Default)]
pub(crate) struct SettledPeers {
    set: HashSet<(Ipv6Addr, u16)>,
    order: VecDeque<(Ipv6Addr, u16)>,
}

impl SettledPeers {
    fn key(addr: SocketAddr) -> (Ipv6Addr, u16) {
        let ip = match addr {
            SocketAddr::V4(a) => a.ip().to_ipv6_mapped(),
            SocketAddr::V6(a) => *a.ip(),
        };
        (ip, addr.port())
    }

    fn contains(&self, addr: SocketAddr) -> bool {
        self.set.contains(&Self::key(addr))
    }

    fn insert(&mut self, addr: SocketAddr) {
        let key = Self::key(addr);
        if !self.set.insert(key) {
            return;
        }
        if self.order.len() >= MAX_SETTLED_PEERS
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        self.order.push_back(key);
    }
}

pub(crate) struct PeerStates {
    pub session_stats: Arc<AggregatePeerStatsAtomic>,

    // This keeps track of live addresses we connected to, for PEX.
    pub live_outgoing_peers: RwLock<HashSet<PeerHandle>>,
    pub stats: AggregatePeerStatsAtomic,
    pub states: DashMap<PeerHandle, Peer>,
    pub settled: Mutex<SettledPeers>,
}

impl Drop for PeerStates {
    fn drop(&mut self) {
        for (_, p) in std::mem::take(&mut self.states).into_iter() {
            p.destroy(self);
        }
    }
}

impl PeerStates {
    pub fn stats(&self) -> AggregatePeerStats {
        self.stats.snapshot()
    }

    pub fn add_if_not_seen(&self, addr: SocketAddr) -> Option<PeerHandle> {
        use dashmap::mapref::entry::Entry;
        // RIPTOR PATCH: see SettledPeers. Done before taking the entry, which locks part of the map.
        if self.states.contains_key(&addr) || self.settled.lock().contains(addr) {
            return None;
        }
        if self.known() >= MAX_KNOWN_PEERS && !self.make_room() {
            return None;
        }
        match self.states.entry(addr) {
            Entry::Occupied(_) => None,
            Entry::Vacant(vac) => {
                vac.insert(Peer::new_with_outgoing_address(addr));
                atomic_inc(&self.stats.queued);
                atomic_inc(&self.session_stats.queued);

                atomic_inc(&self.stats.seen);
                atomic_inc(&self.session_stats.seen);
                Some(addr)
            }
        }
    }

    // RIPTOR PATCH: a failed peer waiting to be retried gives way, or made-up ones could keep real ones out.
    fn make_room(&self) -> bool {
        if self.stats.dead.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let dead = self
            .states
            .iter()
            .find(|e| matches!(e.value().get_state(), PeerState::Dead))
            .map(|e| *e.key());
        if let Some(handle) = dead {
            self.forget_dead(handle);
        }
        dead.is_some()
    }

    // RIPTOR PATCH: how many peers have a full record.
    fn known(&self) -> usize {
        let s = &self.stats;
        [&s.queued, &s.connecting, &s.live, &s.dead, &s.not_needed]
            .iter()
            .map(|c| c.load(Ordering::Relaxed) as usize)
            .sum()
    }

    // RIPTOR PATCH: drops the record of a peer we don't need, keeping the address if it's one we dial.
    pub fn settle(&self, handle: PeerHandle) {
        self.forget_if(handle, true, |s| matches!(s, PeerState::NotNeeded));
    }

    // RIPTOR PATCH: the same for a queued peer we decided not to dial.
    pub fn settle_queued(&self, handle: PeerHandle) {
        self.forget_if(handle, true, |s| matches!(s, PeerState::Queued));
    }

    // RIPTOR PATCH: a dead peer nothing will retry; it may be found again.
    pub fn forget_dead(&self, handle: PeerHandle) {
        self.forget_if(handle, false, |s| matches!(s, PeerState::Dead));
    }

    fn forget_if(&self, handle: PeerHandle, remember: bool, idle: impl FnOnce(&PeerState) -> bool) {
        use dashmap::mapref::entry::Entry;
        // Holding the entry keeps a new connection from claiming the record meanwhile.
        let Entry::Occupied(occ) = self.states.entry(handle) else {
            return;
        };
        if !idle(occ.get().get_state()) {
            return;
        }
        if remember && occ.get().outgoing_address == Some(handle) {
            self.settled.lock().insert(handle);
        }
        let peer = occ.remove();
        self.stats.dec(peer.get_state());
        self.session_stats.dec(peer.get_state());
    }

    // RIPTOR PATCH: newest first, for when the torrent needs peers again.
    pub fn take_settled(&self) -> Vec<SocketAddr> {
        let settled = std::mem::take(&mut *self.settled.lock());
        settled
            .order
            .into_iter()
            .rev()
            .map(|(ip, port)| SocketAddr::new(ip.to_canonical(), port))
            .collect()
    }

    pub fn with_peer<R>(&self, addr: PeerHandle, f: impl FnOnce(&Peer) -> R) -> Option<R> {
        self.states.get(&addr).map(|e| f(e.value()))
    }

    pub fn with_peer_mut<R>(
        &self,
        addr: PeerHandle,
        reason: &'static str,
        f: impl FnOnce(&mut Peer) -> R,
    ) -> Option<R> {
        use crate::torrent_state::utils::timeit;
        timeit(reason, || self.states.get_mut(&addr))
            .map(|e| f(TimedExistence::new(e, reason).value_mut()))
    }

    pub fn with_live<R>(&self, addr: PeerHandle, f: impl FnOnce(&LivePeerState) -> R) -> Option<R> {
        self.with_peer(addr, |peer| peer.get_live().map(f))
            .flatten()
    }

    pub fn with_live_mut<R>(
        &self,
        addr: PeerHandle,
        reason: &'static str,
        f: impl FnOnce(&mut LivePeerState) -> R,
    ) -> Option<R> {
        self.with_peer_mut(addr, reason, |peer| peer.get_live_mut().map(f))
            .flatten()
    }

    pub fn drop_peer(&self, handle: PeerHandle) -> Option<Peer> {
        let p = self.states.remove(&handle).map(|r| r.1)?;
        let s = p.get_state();
        self.stats.dec(s);
        self.session_stats.dec(s);

        Some(p)
    }

    pub fn is_peer_not_interested_and_has_full_torrent(
        &self,
        handle: PeerHandle,
        total_pieces: usize,
    ) -> bool {
        self.with_live(handle, |live| {
            !live.peer_interested && live.has_full_torrent(total_pieces)
        })
        .unwrap_or(false)
    }

    pub fn mark_peer_interested(&self, handle: PeerHandle, is_interested: bool) -> Option<bool> {
        self.with_live_mut(handle, "mark_peer_interested", |live| {
            let prev = live.peer_interested;
            live.peer_interested = is_interested;
            prev
        })
    }

    pub fn update_bitfield(&self, handle: PeerHandle, bitfield: BF) -> Option<()> {
        self.with_live_mut(handle, "update_bitfield", |live| {
            live.bitfield = bitfield;
        })
    }

    pub fn mark_peer_connecting(&self, h: PeerHandle) -> crate::Result<(PeerRx, PeerTx)> {
        let rx = self
            .with_peer_mut(h, "mark_peer_connecting", |peer| {
                peer.idle_to_connecting(self)
                    .ok_or(Error::BugInvalidPeerState)
            })
            .ok_or(Error::BugPeerNotFound)??;
        Ok(rx)
    }

    pub fn reset_peer_backoff(&self, handle: PeerHandle) {
        self.with_peer_mut(handle, "reset_peer_backoff", |p| {
            p.stats.reset_backoff();
        });
    }

    pub fn mark_peer_not_needed(&self, handle: PeerHandle) -> Option<PeerState> {
        let prev = self.with_peer_mut(handle, "mark_peer_not_needed", |peer| {
            peer.set_not_needed(self)
        })?;
        Some(prev)
    }

    pub(crate) fn on_steal(
        &self,
        from_peer: SocketAddr,
        to_peer: SocketAddr,
        stolen_idx: ValidPieceIndex,
    ) {
        self.with_peer(to_peer, |p| {
            atomic_inc(&p.stats.counters.times_i_stole);
        });
        self.with_peer(from_peer, |p| {
            atomic_inc(&p.stats.counters.times_stolen_from_me);
        });
        self.stats.inc_steals();
        self.session_stats.inc_steals();

        self.with_live_mut(from_peer, "send_cancellations", |live| {
            live.cancel_inflight_requests_for_piece(stolen_idx);
        });
    }
}
