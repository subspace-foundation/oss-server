//! The boundary between game logic and the transport.
//!
//! Modules never touch sockets. They queue game packets for players in the
//! zone's [`Outbox`]; a [`Transport`] (the SubSpace core protocol from
//! `oss-net`, or a loopback in tests) turns them into datagrams and feeds
//! decoded game packets back through [`crate::zone::Zone::handle_packet`].
//!
//! The outbox stores packet bytes once in a shared buffer, so sending one
//! packet to every player in an arena costs one copy, not one per recipient,
//! and steady-state sending does not allocate.

use std::net::SocketAddr;

use crate::player::PlayerId;
use crate::zone::Zone;

/// How a packet should be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SendFlags {
    /// Use the reliable channel (ordered, retransmitted).
    pub reliable: bool,
    /// May be dropped under bandwidth pressure (e.g. far-away positions).
    pub droppable: bool,
    /// Send ahead of normal traffic. A reliable packet marked urgent is
    /// instead repeated once by `oss-net` shortly after the first send,
    /// unless it is acked by then (see [`SendFlags::RELIABLE_URGENT`]).
    pub urgent: bool,
}

impl SendFlags {
    /// Unreliable, normal priority.
    pub const UNRELIABLE: SendFlags = SendFlags {
        reliable: false,
        droppable: false,
        urgent: false,
    };
    /// Reliable, normal priority.
    pub const RELIABLE: SendFlags = SendFlags {
        reliable: true,
        droppable: false,
        urgent: false,
    };
    /// Reliable and urgent: `oss-net` repeats it once shortly after the first
    /// send unless it is acked, so one lost datagram does not cost a whole
    /// retransmission timeout. For rare packets drawn on arrival (a kill).
    pub const RELIABLE_URGENT: SendFlags = SendFlags {
        reliable: true,
        droppable: false,
        urgent: true,
    };
    /// Unreliable and droppable.
    pub const DROPPABLE: SendFlags = SendFlags {
        reliable: false,
        droppable: true,
        urgent: false,
    };
}

/// One queued packet.
#[derive(Debug, Clone, Copy)]
pub struct Outgoing {
    /// Recipient.
    pub to: PlayerId,
    /// Delivery flags.
    pub flags: SendFlags,
    start: u32,
    len: u32,
}

/// Why the server is dropping a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disconnect {
    /// The player.
    pub player: PlayerId,
    /// The player's address when the disconnect was queued, so a transport
    /// never drops a newer connection that reused the id.
    pub addr: Option<SocketAddr>,
    /// Reason, for logs.
    pub reason: String,
}

/// Game packets waiting for the transport.
#[derive(Default)]
pub struct Outbox {
    buf: Vec<u8>,
    items: Vec<Outgoing>,
    disconnects: Vec<Disconnect>,
    sized: Vec<(PlayerId, std::sync::Arc<[u8]>)>,
    /// Each sized transfer's tag, if it has one.
    sized_tags: Vec<Option<u64>>,
    limits: Vec<(PlayerId, u16)>,
}

impl Outbox {
    fn push_bytes(&mut self, data: &[u8]) -> (u32, u32) {
        let start = self.buf.len() as u32;
        self.buf.extend_from_slice(data);
        (start, data.len() as u32)
    }

    /// Queues `data` for one player.
    pub fn send(&mut self, to: PlayerId, data: &[u8], flags: SendFlags) {
        if data.is_empty() {
            return;
        }
        let (start, len) = self.push_bytes(data);
        self.items.push(Outgoing {
            to,
            flags,
            start,
            len,
        });
    }

    /// Queues the same `data` for several players, storing it once.
    pub fn send_many(
        &mut self,
        to: impl IntoIterator<Item = PlayerId>,
        data: &[u8],
        flags: SendFlags,
    ) {
        if data.is_empty() {
            return;
        }
        let (start, len) = self.push_bytes(data);
        let before = self.items.len();
        self.items.extend(to.into_iter().map(|to| Outgoing {
            to,
            flags,
            start,
            len,
        }));
        if self.items.len() == before {
            self.buf.truncate(start as usize);
        }
    }

    /// Asks the transport to drop a player's connection.
    pub fn disconnect(
        &mut self,
        player: PlayerId,
        addr: Option<SocketAddr>,
        reason: impl Into<String>,
    ) {
        self.disconnects.push(Disconnect {
            player,
            addr,
            reason: reason.into(),
        });
    }

    /// The bytes of a queued packet.
    pub fn bytes(&self, item: &Outgoing) -> &[u8] {
        let s = item.start as usize;
        self.buf.get(s..s + item.len as usize).unwrap_or(&[])
    }

    /// Queued packets, in order.
    pub fn items(&self) -> &[Outgoing] {
        &self.items
    }

    /// Queued disconnects.
    pub fn disconnects(&self) -> &[Disconnect] {
        &self.disconnects
    }

    /// Queues a large payload (a map or file) as a sized transfer (`00 0A`),
    /// which the client reassembles before handling it as one game packet.
    /// The bytes are shared, so many players can download one map cheaply.
    pub fn send_sized(&mut self, to: PlayerId, data: std::sync::Arc<[u8]>) {
        self.sized.push((to, data));
        self.sized_tags.push(None);
    }

    /// Queues a sized transfer as [`Outbox::send_sized`] does, tagged `token`:
    /// once the client has acknowledged all of it, or it will not go (the
    /// transport dropped it), the transport raises [`SizedSent`] with the
    /// token. Nothing is raised for a player whose connection closes first.
    pub fn send_sized_tagged(&mut self, to: PlayerId, data: std::sync::Arc<[u8]>, token: u64) {
        self.sized.push((to, data));
        self.sized_tags.push(Some(token));
    }

    /// Queued sized transfers.
    pub fn sized(&self) -> &[(PlayerId, std::sync::Arc<[u8]>)] {
        &self.sized
    }

    /// The tag of the `i`th queued sized transfer, if it has one.
    pub fn sized_tag(&self, i: usize) -> Option<u64> {
        self.sized_tags.get(i).copied().flatten()
    }

    /// Asks the transport to switch a player's connection to the transport
    /// limits of a granted `max_datagram` of `n` bytes (spec page
    /// `extension-packet`, "Core transport with `max_datagram`"). Queued after
    /// the `CAPS_ACK` that grants it; the transport applies it after sending
    /// what was queued before it, and before the connection's next datagram.
    pub fn use_limits(&mut self, to: PlayerId, max_datagram: u16) {
        self.limits.push((to, max_datagram));
    }

    /// Queued limit switches: each player and its granted `max_datagram`.
    pub fn limits(&self) -> &[(PlayerId, u16)] {
        &self.limits
    }

    /// True if nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
            && self.disconnects.is_empty()
            && self.sized.is_empty()
            && self.limits.is_empty()
    }

    /// Empties the queue, keeping its capacity.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.items.clear();
        self.disconnects.clear();
        self.sized.clear();
        self.sized_tags.clear();
        self.limits.clear();
    }
}

/// One configured game listen socket (ASSS `[Listen]`, `[Listen1]` ..
/// `[Listen9]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenSpec {
    /// Where to bind (`BindAddress`, default all interfaces, and `Port`).
    pub addr: SocketAddr,
    /// `AllowVIE`: SubSpace 1.34 / VIE-protocol clients may connect.
    pub allow_vie: bool,
    /// `AllowCont`: Continuum clients may connect.
    pub allow_cont: bool,
    /// `ConnectAs`: the virtual server this socket presents, if any. Its
    /// players start in the arena of that name, and its population and
    /// directory entry are counted separately.
    pub connect_as: Option<String>,
}

/// The listen sockets `global.conf` asks for (ASSS `net.c`): `[Listen]` and
/// `[Listen1]`..`[Listen9]`, each needing a `Port`.
pub fn listen_specs(g: &crate::config::ConfigFile) -> Vec<ListenSpec> {
    let mut out = Vec::new();
    for i in 0..10 {
        let sec = if i == 0 {
            "Listen".to_owned()
        } else {
            format!("Listen{i}")
        };
        let port = g.get_int(&sec, "Port", -1);
        let Ok(port) = u16::try_from(port) else {
            if i == 0 && g.get(&sec, "Port").is_none() {
                // no [Listen] Port at all: ASSS's sample zone uses 5000
                out.push(ListenSpec {
                    addr: SocketAddr::from(([0, 0, 0, 0], 5000)),
                    allow_vie: true,
                    allow_cont: true,
                    connect_as: None,
                });
            }
            continue;
        };
        let ip = g
            .get(&sec, "BindAddress")
            .and_then(|a| a.trim().parse::<std::net::IpAddr>().ok())
            .unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        out.push(ListenSpec {
            addr: SocketAddr::new(ip, port),
            allow_vie: g.get_int(&sec, "AllowVIE", 1) != 0,
            allow_cont: g.get_int(&sec, "AllowCont", 1) != 0,
            connect_as: g
                .get(&sec, "ConnectAs")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned),
        });
    }
    out
}

/// The listen sockets a running server bound, in config order (index =
/// the `listen` argument of [`Transport::on_datagram`]). Set by the
/// runtime; zones that never start have the configured specs instead.
#[derive(Debug, Clone, Default)]
pub struct Listeners(pub Vec<ListenSpec>);

impl Listeners {
    /// The listeners: bound ones if the server started, else the config.
    pub fn of(zone: &Zone) -> Vec<ListenSpec> {
        match zone.res.get::<Listeners>() {
            Some(l) if !l.0.is_empty() => l.0.clone(),
            _ => listen_specs(zone.cfg.global()),
        }
    }
}

/// Sends raw datagrams. Implemented over the UDP sockets by the runtime.
pub trait DatagramIo: Send + Sync {
    /// Sends one datagram from listen socket `listen`; failures (full
    /// buffers) are dropped like UDP loss.
    fn send_to(&self, listen: usize, data: &[u8], to: SocketAddr);
}

/// Turns datagrams into game packets and back. Owned by the game loop and
/// driven on the game thread, so it may borrow the zone mutably.
pub trait Transport: Send {
    /// A datagram arrived from `from` on listen socket `listen`.
    fn on_datagram(
        &mut self,
        zone: &mut Zone,
        io: &dyn DatagramIo,
        listen: usize,
        from: SocketAddr,
        data: &[u8],
    );

    /// Moves the zone's outbox onto the wire. Called after each batch of
    /// input and every tick.
    fn flush(&mut self, zone: &mut Zone, io: &dyn DatagramIo);

    /// Once per tick: retransmissions, keepalives, timeouts.
    fn tick(&mut self, zone: &mut Zone, io: &dyn DatagramIo);

    /// The server is stopping: say goodbye to every connection.
    fn shutdown(&mut self, zone: &mut Zone, io: &dyn DatagramIo) {
        self.flush(zone, io);
    }
}

/// Raised when a sized transfer queued with [`Outbox::send_sized_tagged`] has
/// gone: the client acknowledged all of it, or the transport dropped it.
#[derive(Debug, Clone, Copy)]
pub struct SizedSent {
    /// The player it was for.
    pub player: PlayerId,
    /// Its tag.
    pub token: u64,
}

impl crate::registry::Event for SizedSent {}

/// A transport with no network at all: queued packets are kept per player
/// for inspection. Used by tests and by tools that drive the zone directly.
#[derive(Default)]
pub struct Loopback {
    sent: std::collections::HashMap<PlayerId, Vec<(Vec<u8>, SendFlags)>>,
    dropped: Vec<Disconnect>,
}

impl Loopback {
    /// Moves the zone's outbox into the per-player mailboxes.
    pub fn collect(&mut self, zone: &mut Zone) {
        let out = zone.take_outbox();
        for item in out.items() {
            self.sent
                .entry(item.to)
                .or_default()
                .push((out.bytes(item).to_vec(), item.flags));
        }
        let mut gone = Vec::new();
        for (i, (to, data)) in out.sized().iter().enumerate() {
            self.sent
                .entry(*to)
                .or_default()
                .push((data.to_vec(), SendFlags::RELIABLE));
            if let Some(token) = out.sized_tag(i) {
                gone.push(SizedSent { player: *to, token });
            }
        }
        self.dropped.extend(out.disconnects().iter().cloned());
        zone.return_outbox(out);
        // delivered at once: each is acknowledged as it is collected
        for ev in gone {
            zone.fire(&ev);
        }
    }

    /// Takes everything sent to `player` so far.
    pub fn take(&mut self, player: PlayerId) -> Vec<(Vec<u8>, SendFlags)> {
        self.sent.remove(&player).unwrap_or_default()
    }

    /// Takes the disconnects requested so far.
    pub fn take_disconnects(&mut self) -> Vec<Disconnect> {
        std::mem::take(&mut self.dropped)
    }
}

impl Transport for Loopback {
    fn on_datagram(&mut self, _: &mut Zone, _: &dyn DatagramIo, _: usize, _: SocketAddr, _: &[u8]) {
    }

    fn flush(&mut self, zone: &mut Zone, _: &dyn DatagramIo) {
        self.collect(zone);
    }

    fn tick(&mut self, _: &mut Zone, _: &dyn DatagramIo) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_stores_bytes_once() {
        let mut o = Outbox::default();
        o.send_many(
            [PlayerId(1), PlayerId(2)],
            &[1, 2, 3],
            SendFlags::UNRELIABLE,
        );
        o.send(PlayerId(3), &[9], SendFlags::RELIABLE);
        o.send_many([], &[7, 7], SendFlags::UNRELIABLE);
        assert_eq!(o.buf.len(), 4);
        let got: Vec<_> = o
            .items()
            .iter()
            .map(|i| (i.to, o.bytes(i).to_vec()))
            .collect();
        assert_eq!(
            got,
            vec![
                (PlayerId(1), vec![1, 2, 3]),
                (PlayerId(2), vec![1, 2, 3]),
                (PlayerId(3), vec![9])
            ]
        );
        o.clear();
        assert!(o.is_empty());
    }
}
