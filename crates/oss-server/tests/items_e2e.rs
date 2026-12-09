//! End to end over UDP: a running zone with the `items` module attached, and
//! two bots connecting with VIE encryption. One holds the shop pack and buys
//! through `BUY`; the other is a classic client and buys with `?buy`. Both
//! get the item's effect in their own settings packet. Every name, item and
//! price is invented for the test.

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use oss_net::{Config, Connection, Event, VieClientHandshake};
use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::ext::shop::{Inventory, ShopMessage, Stack, status};
use oss_proto::ext::{self, Capabilities, Caps, Frame, Message, PackEntry, Via};
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::clientset::{OverrideKey, S2C_SETTINGS, SETTINGS_LEN, SettingsBlock};
use oss_server::modules::DEFAULT_MODULES;
use oss_server::runtime::ServerBuilder;

const GLOBAL: &str = "\
[Listen]
Port = 0
BindAddress = 127.0.0.1
[Packs]
Optional = example.shop 1.0.0
[Items]
StartMoney = 500
Category1 = Power
[Item1]
Name = Bot Cell
Category = 1
Buy = 200
Sell = 100
Ships = all
Max = 2
Props = energy:150
";

const ARENA: &str = "\
[Modules]
AttachModules = items
[Warbird]
InitialEnergy = 1000
MaximumEnergy = 1500
";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pack_zip() -> Vec<u8> {
    let name = b"README.txt";
    let data = b"e2e shop pack";
    let n = (name.len() as u16).to_le_bytes();
    let len = (data.len() as u32).to_le_bytes();
    let mut z = Vec::new();
    z.extend_from_slice(b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0, 0]);
    z.extend_from_slice(name);
    z.extend_from_slice(data);
    let cd = z.len() as u32;
    z.extend_from_slice(b"PK\x01\x02\x14\0\x14\0\0\0\0\0\0\0\0\0\0\0\0\0");
    z.extend_from_slice(&len);
    z.extend_from_slice(&len);
    z.extend_from_slice(&n);
    z.extend_from_slice(&[0; 12]);
    z.extend_from_slice(&0u32.to_le_bytes());
    z.extend_from_slice(name);
    let cd_len = z.len() as u32 - cd;
    z.extend_from_slice(b"PK\x05\x06\0\0\0\0\x01\0\x01\0");
    z.extend_from_slice(&cd_len.to_le_bytes());
    z.extend_from_slice(&cd.to_le_bytes());
    z.extend_from_slice(&[0, 0]);
    z
}

fn temp_zone() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("oss-items-e2e-{}-{nanos}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh directory");
    let owned = TempDir(dir);
    let zip = pack_zip();
    let files: [(&str, &[u8]); 5] = [
        ("conf/global.conf", GLOBAL.as_bytes()),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n",
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_go = 1\ncmd_buy = 1\ncmd_money = 1\n",
        ),
        ("arenas/(default)/arena.conf", ARENA.as_bytes()),
        ("packs/example.shop-1.0.0.zip", &zip),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// A bot: a UDP socket and a client connection, VIE encrypted.
struct Bot {
    sock: UdpSocket,
    server: SocketAddr,
    conn: Connection,
    start: Instant,
    inbox: Vec<Vec<u8>>,
    connected: bool,
}

impl Bot {
    fn connect(server: SocketAddr, seed: u32) -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sock.set_read_timeout(Some(Duration::from_millis(5)))
            .expect("timeout");
        let mut bot = Self {
            sock,
            server,
            conn: Connection::client(Config::client(), Box::new(VieClientHandshake::new(seed)), 0),
            start: Instant::now(),
            inbox: Vec::new(),
            connected: false,
        };
        let until = Instant::now() + Duration::from_secs(10);
        while !bot.connected && Instant::now() < until {
            bot.pump();
        }
        assert!(bot.connected, "connected");
        bot
    }

    fn pump(&mut self) {
        let now = self.start.elapsed().as_millis() as u64;
        self.conn.tick(now);
        while let Some(d) = self.conn.poll_transmit() {
            let _ = self.sock.send_to(&d, self.server);
        }
        let mut buf = [0u8; 2048];
        while let Ok((n, _)) = self.sock.recv_from(&mut buf) {
            let now = self.start.elapsed().as_millis() as u64;
            self.conn.handle_datagram(now, &buf[..n]);
        }
        while let Some(e) = self.conn.poll_event() {
            match e {
                Event::Connected => self.connected = true,
                Event::Packet(p) => self.inbox.push(p),
                _ => {}
            }
        }
        while let Some(d) = self.conn.poll_transmit() {
            let _ = self.sock.send_to(&d, self.server);
        }
    }

    fn send(&mut self, p: &[u8]) {
        self.conn.send(p, true);
        self.pump();
    }

    /// Pumps until `pred` matches a received packet and takes that packet
    /// (the first match) out of the inbox.
    fn wait(&mut self, what: &str, pred: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if let Some(i) = self.inbox.iter().position(|p| pred(p)) {
                return self.inbox.remove(i);
            }
            self.pump();
        }
        panic!(
            "no {what}; inbox: {:?}",
            self.inbox.iter().map(|p| p[0]).collect::<Vec<_>>()
        );
    }

    fn shop(&mut self, what: &str, pred: impl Fn(&ShopMessage) -> bool) -> ShopMessage {
        let raw = self.wait(what, |p| decode_shop(p).is_some_and(|m| pred(&m)));
        decode_shop(&raw).expect("shop message")
    }

    fn settings(&mut self) -> SettingsBlock {
        let raw = self.wait("settings", |p| {
            p.first() == Some(&S2C_SETTINGS) && p.len() == SETTINGS_LEN
        });
        SettingsBlock::from_bytes(raw.try_into().expect("length"))
    }

    fn login_and_enter(&mut self, name: &str, packed: bool) {
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 7,
            connect_type: 4,
            timezone_bias: 0,
            unknown1: 0,
            client_version: 134,
            field444: 444,
            bound_ip: 0,
            permission_id: 1,
            server_ip: 0,
            bound_port: 0,
            redirect_id: 0,
            using_proxy: 0,
            unused: 0,
            cont_id: None,
        }
        .encode(&mut buf);
        self.send(&buf);
        self.wait("login response", |p| {
            p.first() == Some(&s2c::kind::LOGIN_RESPONSE)
        });
        if packed {
            let caps = Frame::control(Message::Caps(Caps {
                ext_protocol: 1,
                api_version: 1,
                caps: Capabilities::default(),
                packs: vec![PackEntry {
                    id: "example.shop".into(),
                    version: [1, 0, 0],
                    sha256: sha256(&pack_zip()),
                }],
            }));
            self.send(&caps.encode(Via::DATAGRAM).expect("encode"));
            self.wait("CAPS_ACK", |p| {
                p.first() == Some(&ext::TYPE)
                    && matches!(
                        Frame::decode(p, Via::DATAGRAM).map(|f| f.message),
                        Ok(Message::CapsAck(_))
                    )
            });
        }
        buf.clear();
        GoArena {
            ship: 8,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.send(&buf);
        self.wait("entering arena", |p| {
            p.first() == Some(&s2c::kind::ENTERING_ARENA)
        });
    }

    fn data(&mut self, m: &ShopMessage) {
        let f = Frame::data(0, m.encode().expect("encode"));
        self.send(&f.encode(Via::DATAGRAM).expect("encode"));
    }

    fn chat(&mut self, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.send(&buf);
    }

    fn chat_line(&mut self, starts: &str) -> String {
        let raw = self.wait("chat", |p| {
            p.first() == Some(&s2c::kind::CHAT)
                && S2CChat::decode(p).is_ok_and(|c| c.0.text.starts_with(starts.as_bytes()))
        });
        String::from_utf8_lossy(&S2CChat::decode(&raw).expect("chat").0.text).into_owned()
    }
}

fn decode_shop(p: &[u8]) -> Option<ShopMessage> {
    if p.first() != Some(&ext::TYPE) {
        return None;
    }
    let f = Frame::decode(p, Via::DATAGRAM)
        .or_else(|_| Frame::decode(p, Via::Sized))
        .ok()?;
    match f.message {
        Message::Data(b) => ShopMessage::decode(&b).ok(),
        _ => None,
    }
}

fn energy(b: &SettingsBlock) -> u32 {
    b.get(OverrideKey::lookup("Warbird", "InitialEnergy").expect("setting"))
}

#[test]
fn bots_buy_over_udp_and_get_the_effect() {
    let dir = temp_zone();
    let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
    modules.extend(["extension", "items"]);
    let server = ServerBuilder::new(&dir.0)
        .modules(modules)
        .start()
        .expect("server");
    let addr = server.listen_addrs()[0];

    // The pack bot: the catalogue arrives in a sized transfer, then its
    // inventory.
    let mut packed = Bot::connect(addr, 11);
    packed.login_and_enter("shop-bot", true);
    let ShopMessage::Catalog(cat) =
        packed.shop("CATALOG", |m| matches!(m, ShopMessage::Catalog(_)))
    else {
        unreachable!()
    };
    assert_eq!(cat.items.len(), 1);
    assert_eq!(cat.items[0].name, "Bot Cell");
    let before = packed.settings();
    assert_eq!(energy(&before), 1000);
    packed.send(&[c2s::kind::SET_SHIP, 0]);
    packed.shop(
        "Warbird inventory",
        |m| matches!(m, ShopMessage::Inventory(i) if i.ship == 0),
    );

    packed.data(&ShopMessage::Buy {
        req: 1,
        item_id: 1,
        count: 2,
    });
    let ShopMessage::Result(r) = packed.shop("RESULT", |m| matches!(m, ShopMessage::Result(_)))
    else {
        unreachable!()
    };
    assert_eq!((r.req, r.status), (1, status::OK), "{}", r.message);
    assert_eq!(
        packed.shop("INVENTORY after the buy", |m| {
            matches!(m, ShopMessage::Inventory(i) if !i.items.is_empty())
        }),
        ShopMessage::Inventory(Inventory {
            money: 100,
            ship: 0,
            exp: Some(0),
            items: vec![Stack {
                item_id: 1,
                count: 2
            }]
        })
    );
    assert_eq!(
        energy(&packed.settings()),
        1300,
        "the item's effect arrived"
    );

    // A classic bot buys with a chat command and gets the same effect.
    let mut classic = Bot::connect(addr, 12);
    classic.login_and_enter("classic-bot", false);
    assert_eq!(energy(&classic.settings()), 1000);
    classic.send(&[c2s::kind::SET_SHIP, 0]);
    classic.chat("?buy bot cell");
    assert_eq!(
        classic.chat_line("Bought"),
        "Bought 1 x Bot Cell for 200. You have 300."
    );
    assert_eq!(energy(&classic.settings()), 1150);
    classic.chat("?buy bot cell 2");
    assert_eq!(
        classic.chat_line("Your hull"),
        "Your hull holds at most 2 x Bot Cell."
    );

    assert!(server.stop().is_some());
}
