//! ASSS's game file format (`funky/record.c`), byte for byte.
//!
//! A file is a header, written uncompressed, then a gzip stream of events.
//! Every number is little-endian, and the structs are packed.
//!
//! The header's `recorded` field is a C `time_t`, which ASSS writes as it is
//! in memory: 8 bytes on 64-bit hosts, 4 on 32-bit and old Windows builds.
//! This writes 8 bytes, as 64-bit ASSS does, and reads both. The `offset`
//! field tells them apart: it is where the events start, so it is 92 or more
//! after an 8-byte field and 88 to 91 after a 4-byte one. (ASSS never writes
//! the comments that may follow the header, so in practice it is 92 or 88.)

use std::io::{self, Read};

/// The magic of a finished file.
pub const MAGIC: &[u8; 8] = b"asssgame";
/// The magic while a file is being recorded; replaced when it is finished.
pub const MAGIC_UNFINISHED: &[u8; 8] = b"ass$game";
/// The only version ASSS reads and writes.
pub const VERSION: u32 = 2;
/// The header's length with an 8-byte `time_t`.
pub const HEADER_LEN: usize = 92;
/// The header's length with a 4-byte `time_t`.
pub const HEADER_LEN_32: usize = 88;
/// Where the `events`, `endtime` and `maxpid` fields start.
pub const EVENTS_FIELD: u64 = 16;
/// ASSS's `char[24]` name fields hold 23 characters and a NUL.
const NAME: usize = 24;

/// Event types (ASSS `EV_*`).
pub mod ev {
    pub const NULL: i16 = 0;
    pub const ENTER: i16 = 1;
    pub const LEAVE: i16 = 2;
    pub const SHIPCHANGE: i16 = 3;
    pub const FREQCHANGE: i16 = 4;
    pub const KILL: i16 = 5;
    pub const CHAT: i16 = 6;
    pub const POS: i16 = 7;
    pub const PACKET: i16 = 8;
}

/// ASSS `struct file_header`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// `asssgame` once finished.
    pub magic: [u8; 8],
    /// [`VERSION`].
    pub version: u32,
    /// Where the events start, from the beginning of the file.
    pub offset: u32,
    /// The number of events, not counting the players already in the arena.
    pub events: u32,
    /// When the game ended, in ticks from its start.
    pub endtime: u32,
    /// The highest pid in the file.
    pub maxpid: u32,
    /// The arena's spectator freq.
    pub specfreq: u32,
    /// When it was recorded, in seconds since 1970.
    pub recorded: i64,
    /// The map's checksum (ASSS `GetChecksum(arena, MODMAN_MAGIC)`).
    pub mapchecksum: u32,
    /// Who recorded it.
    pub recorder: String,
    /// The arena recorded.
    pub arenaname: String,
}

fn put_name(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    let n = b.len().min(NAME - 1);
    out.extend_from_slice(&b[..n]);
    out.resize(out.len() + NAME - n, 0);
}

fn get_name(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn i16_at(b: &[u8], at: usize) -> i16 {
    i16::from_le_bytes([b[at], b[at + 1]])
}

impl Header {
    /// The header with an 8-byte `time_t` ([`HEADER_LEN`] bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN);
        out.extend_from_slice(&self.magic);
        for v in [
            self.version,
            self.offset,
            self.events,
            self.endtime,
            self.maxpid,
            self.specfreq,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.recorded.to_le_bytes());
        out.extend_from_slice(&self.mapchecksum.to_le_bytes());
        put_name(&mut out, &self.recorder);
        put_name(&mut out, &self.arenaname);
        out
    }

    /// The header with a 4-byte `time_t` ([`HEADER_LEN_32`] bytes), as
    /// 32-bit ASSS builds write it.
    pub fn encode_32(&self) -> Vec<u8> {
        let mut out = self.encode();
        out.drain(36..40);
        out[32..36].copy_from_slice(&(self.recorded as i32).to_le_bytes());
        out
    }

    /// Reads a header of either layout from the start of a file; `b` holds
    /// up to [`HEADER_LEN`] bytes. None when there are too few.
    pub fn decode(b: &[u8]) -> Option<Header> {
        if b.len() < HEADER_LEN_32 {
            return None;
        }
        let offset = u32_at(b, 12);
        let wide = offset as usize >= HEADER_LEN;
        if wide && b.len() < HEADER_LEN {
            return None;
        }
        let (recorded, rest) = if wide {
            (
                i64::from_le_bytes(b[32..40].try_into().expect("8 bytes")),
                40,
            )
        } else {
            (i64::from(u32_at(b, 32) as i32), 36)
        };
        Some(Header {
            magic: b[..8].try_into().expect("8 bytes"),
            version: u32_at(b, 8),
            offset,
            events: u32_at(b, 16),
            endtime: u32_at(b, 20),
            maxpid: u32_at(b, 24),
            specfreq: u32_at(b, 28),
            recorded,
            mapchecksum: u32_at(b, rest),
            recorder: get_name(&b[rest + 4..rest + 4 + NAME]),
            arenaname: get_name(&b[rest + 4 + NAME..rest + 4 + 2 * NAME]),
        })
    }
}

/// One event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `EV_NULL`, skipped.
    Null,
    /// A player entered (or was in the arena when recording started).
    Enter {
        pid: i16,
        name: String,
        squad: String,
        ship: u16,
        freq: u16,
    },
    /// A player left.
    Leave { pid: i16 },
    /// A player changed ship (and maybe freq).
    ShipChange { pid: i16, ship: i16, freq: i16 },
    /// A player changed freq only.
    FreqChange { pid: i16, freq: i16 },
    /// A kill.
    Kill {
        killer: i16,
        killed: i16,
        pts: i16,
        flags: i16,
    },
    /// Arena, public or spectator-team chat; `msg` without its NUL.
    Chat {
        pid: i16,
        kind: u8,
        sound: u8,
        msg: Vec<u8>,
    },
    /// A position packet as the player sent it, except that its type byte
    /// holds its length and its time field holds the player's pid.
    Pos(Vec<u8>),
    /// An S2C packet (ASSS never writes these: its recording of them is
    /// commented out, but it plays them back).
    Packet { reliable: bool, data: Vec<u8> },
}

impl Event {
    /// ASSS `get_event_pid`: the highest pid it names.
    pub fn pid(&self) -> i64 {
        match self {
            Event::Enter { pid, .. }
            | Event::Leave { pid }
            | Event::ShipChange { pid, .. }
            | Event::FreqChange { pid, .. }
            | Event::Chat { pid, .. } => i64::from(*pid),
            Event::Pos(d) => i64::from(u32_at(d, 2)),
            Event::Kill { killer, killed, .. } => i64::from(*killer.max(killed)),
            Event::Null | Event::Packet { .. } => 0,
        }
    }

    /// Appends the event at time `tm`. Packets aren't written (ASSS doesn't
    /// record them).
    pub fn encode(&self, tm: u32, out: &mut Vec<u8>) {
        let head = |out: &mut Vec<u8>, ty: i16| {
            out.extend_from_slice(&tm.to_le_bytes());
            out.extend_from_slice(&ty.to_le_bytes());
        };
        let i16s = |out: &mut Vec<u8>, v: &[i16]| {
            for x in v {
                out.extend_from_slice(&x.to_le_bytes());
            }
        };
        match self {
            Event::Null => head(out, ev::NULL),
            Event::Enter {
                pid,
                name,
                squad,
                ship,
                freq,
            } => {
                head(out, ev::ENTER);
                i16s(out, &[*pid]);
                put_name(out, name);
                put_name(out, squad);
                out.extend_from_slice(&ship.to_le_bytes());
                out.extend_from_slice(&freq.to_le_bytes());
            }
            Event::Leave { pid } => {
                head(out, ev::LEAVE);
                i16s(out, &[*pid]);
            }
            Event::ShipChange { pid, ship, freq } => {
                head(out, ev::SHIPCHANGE);
                i16s(out, &[*pid, *ship, *freq]);
            }
            Event::FreqChange { pid, freq } => {
                head(out, ev::FREQCHANGE);
                i16s(out, &[*pid, *freq]);
            }
            Event::Kill {
                killer,
                killed,
                pts,
                flags,
            } => {
                head(out, ev::KILL);
                i16s(out, &[*killer, *killed, *pts, *flags]);
            }
            Event::Chat {
                pid,
                kind,
                sound,
                msg,
            } => {
                head(out, ev::CHAT);
                i16s(out, &[*pid]);
                out.extend_from_slice(&[*kind, *sound]);
                out.extend_from_slice(&(msg.len() as u16 + 1).to_le_bytes());
                out.extend_from_slice(msg);
                out.push(0);
            }
            Event::Pos(d) => {
                head(out, ev::POS);
                out.extend_from_slice(d);
            }
            Event::Packet { .. } => {}
        }
    }
}

/// Why reading stopped early, with ASSS's log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bad(pub String);

/// Reads events from the decompressed stream.
pub struct Reader<R> {
    r: R,
}

/// Reads exactly `buf.len()` bytes; false at the end of the stream or on an
/// error (ASSS stops playback on a short read, too).
fn fill(r: &mut impl Read, buf: &mut [u8]) -> bool {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => return false,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

impl<R: Read> Reader<R> {
    pub fn new(r: R) -> Self {
        Reader { r }
    }

    /// The next event and its time. `Ok(None)` at the end of the file.
    pub fn next_event(&mut self) -> Result<Option<(u32, Event)>, Bad> {
        let mut h = [0u8; 6];
        if !fill(&mut self.r, &mut h) {
            return Ok(None);
        }
        let tm = u32_at(&h, 0);
        let ty = i16_at(&h, 4);
        let mut rest = |n: usize| -> Option<Vec<u8>> {
            let mut b = vec![0; n];
            fill(&mut self.r, &mut b).then_some(b)
        };
        let ev = match ty {
            ev::NULL => Some(Event::Null),
            ev::ENTER => rest(54).map(|b| Event::Enter {
                pid: i16_at(&b, 0),
                name: get_name(&b[2..26]),
                squad: get_name(&b[26..50]),
                ship: i16_at(&b, 50) as u16,
                freq: i16_at(&b, 52) as u16,
            }),
            ev::LEAVE => rest(2).map(|b| Event::Leave { pid: i16_at(&b, 0) }),
            ev::SHIPCHANGE => rest(6).map(|b| Event::ShipChange {
                pid: i16_at(&b, 0),
                ship: i16_at(&b, 2),
                freq: i16_at(&b, 4),
            }),
            ev::FREQCHANGE => rest(4).map(|b| Event::FreqChange {
                pid: i16_at(&b, 0),
                freq: i16_at(&b, 2),
            }),
            ev::KILL => rest(8).map(|b| Event::Kill {
                killer: i16_at(&b, 0),
                killed: i16_at(&b, 2),
                pts: i16_at(&b, 4),
                flags: i16_at(&b, 6),
            }),
            ev::CHAT => match rest(6) {
                None => None,
                Some(b) => {
                    let len = u16::from_le_bytes([b[4], b[5]]) as usize;
                    if !(1..512).contains(&len) {
                        return Err(Bad(format!("bad chat msg length: {len}")));
                    }
                    rest(len).map(|mut msg| {
                        let end = msg.iter().position(|&c| c == 0).unwrap_or(msg.len());
                        msg.truncate(end);
                        Event::Chat {
                            pid: i16_at(&b, 0),
                            kind: b[2],
                            sound: b[3],
                            msg,
                        }
                    })
                }
            },
            ev::POS => match rest(1) {
                None => None,
                Some(b) => {
                    let len = b[0] as usize;
                    if !matches!(len, 22 | 24 | 32) {
                        return Err(Bad(format!("bad position length: {len}")));
                    }
                    rest(len - 1).map(|more| {
                        let mut d = b;
                        d.extend_from_slice(&more);
                        Event::Pos(d)
                    })
                }
            },
            ev::PACKET => match rest(2) {
                None => None,
                Some(b) => {
                    let len = i16_at(&b, 0);
                    let reliable = len < 0;
                    let n = len.unsigned_abs() as usize;
                    if !(1..4000).contains(&n) {
                        return Err(Bad(format!("bad general packet length: {n}")));
                    }
                    rest(n).map(|data| Event::Packet { reliable, data })
                }
            },
            other => return Err(Bad(format!("bad event type in game file: {other}"))),
        };
        Ok(ev.map(|e| (tm, e)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            magic: *MAGIC,
            version: VERSION,
            offset: HEADER_LEN as u32,
            events: 5,
            endtime: 1234,
            maxpid: 7,
            specfreq: 8025,
            recorded: 1_700_000_000,
            mapchecksum: 0xdead_beef,
            recorder: "a name longer than twenty-three".into(),
            arenaname: "0".into(),
        }
    }

    #[test]
    fn header_layouts() {
        let h = header();
        let b = h.encode();
        assert_eq!(b.len(), HEADER_LEN);
        let back = Header::decode(&b).unwrap();
        assert_eq!(back.recorder, "a name longer than twen");
        assert_eq!(back.recorder.len(), 23);
        assert_eq!(
            Header {
                recorder: h.recorder.clone(),
                ..back
            },
            h
        );

        let narrow = Header {
            offset: HEADER_LEN_32 as u32,
            ..header()
        };
        let b = narrow.encode_32();
        assert_eq!(b.len(), HEADER_LEN_32);
        let back = Header::decode(&b).unwrap();
        assert_eq!(back.recorded, 1_700_000_000);
        assert_eq!(back.mapchecksum, 0xdead_beef);
        assert_eq!(back.arenaname, "0");
        assert!(Header::decode(&b[..80]).is_none());
    }

    #[test]
    fn events_round_trip() {
        let mut pos = vec![22u8, 3];
        pos.extend_from_slice(&9u32.to_le_bytes());
        pos.resize(22, 1);
        let evs = [
            Event::Enter {
                pid: 3,
                name: "alpha".into(),
                squad: "sq".into(),
                ship: 1,
                freq: 2,
            },
            Event::ShipChange {
                pid: 3,
                ship: 2,
                freq: 4,
            },
            Event::FreqChange { pid: 3, freq: 5 },
            Event::Kill {
                killer: 3,
                killed: 4,
                pts: 10,
                flags: 1,
            },
            Event::Chat {
                pid: 3,
                kind: 2,
                sound: 0,
                msg: b"hi".to_vec(),
            },
            Event::Pos(pos),
            Event::Leave { pid: 3 },
        ];
        let mut b = Vec::new();
        for (i, e) in evs.iter().enumerate() {
            e.encode(i as u32 * 10, &mut b);
        }
        // ASSS's struct sizes
        assert_eq!(b.len(), 60 + 12 + 10 + 14 + (12 + 3) + (6 + 22) + 8);
        let mut r = Reader::new(&b[..]);
        for (i, e) in evs.iter().enumerate() {
            assert_eq!(r.next_event().unwrap(), Some((i as u32 * 10, e.clone())));
        }
        assert_eq!(r.next_event().unwrap(), None);
        assert_eq!(evs[5].pid(), 9);
    }

    #[test]
    fn bad_events() {
        let read = |b: &[u8]| Reader::new(b).next_event();
        let mut b = 0u32.to_le_bytes().to_vec();
        b.extend_from_slice(&9i16.to_le_bytes());
        assert_eq!(read(&b), Err(Bad("bad event type in game file: 9".into())));
        let mut b = 0u32.to_le_bytes().to_vec();
        b.extend_from_slice(&ev::POS.to_le_bytes());
        b.push(23);
        assert_eq!(read(&b), Err(Bad("bad position length: 23".into())));
        let mut b = 0u32.to_le_bytes().to_vec();
        b.extend_from_slice(&ev::CHAT.to_le_bytes());
        b.extend_from_slice(&[0, 0, 2, 0, 0, 0]);
        assert_eq!(read(&b), Err(Bad("bad chat msg length: 0".into())));
        // a packet event, as ASSS reads it
        let mut b = 0u32.to_le_bytes().to_vec();
        b.extend_from_slice(&ev::PACKET.to_le_bytes());
        b.extend_from_slice(&(-3i16).to_le_bytes());
        b.extend_from_slice(&[0x13, 1, 0]);
        assert_eq!(
            read(&b),
            Ok(Some((
                0,
                Event::Packet {
                    reliable: true,
                    data: vec![0x13, 1, 0]
                }
            )))
        );
        // cut short: the end
        assert_eq!(read(&b[..9]), Ok(None));
    }
}
