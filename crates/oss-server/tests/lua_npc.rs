//! `npc` and `rpg` (lua-server-api 0.10.0, in part) in a zone: a module
//! the zone admits spawns NPCs of its own pack through the NPC module's
//! spawn path, reads and drives them through handles, and reads and gives
//! players' progress through the `rpg` module, which keeps it; a module
//! with no NPC fields, or one `[Lua] NpcModules` doesn't admit, sees `npc`
//! and `rpg` as `nil`. Every name, pack and map here is invented for the
//! test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use oss_proto::Packet;
use oss_proto::c2s::{self, GoArena, Login};
use oss_proto::common::chat_type;
use oss_proto::s2c::{self, ChatBody, S2CChat};
use oss_proto::wire::FixedStr;

use oss_server::arena::ArenaId;
use oss_server::modules::DEFAULT_MODULES;
use oss_server::modules::core as core_mod;
use oss_server::modules::features::ServerApi;
use oss_server::modules::npc;
use oss_server::modules::npc::dialogue::Progression;
use oss_server::net::Loopback;
use oss_server::player::{ClientKind, PlayerId};
use oss_server::runtime::ServerBuilder;
use oss_server::time::Ticks;
use oss_server::zone::Zone;

const DRONE: &str = r#"format = 1
id = "drone"
name = "Scrap Drone"
attitude = "neutral"
[stats]
hp = 300
ship = 3
[behaviour]
initial = "patrol"
states = [ { id = "patrol", kind = "idle" }, { id = "rest", kind = "idle" } ]
"#;

const BARGE: &str = r#"format = 1
id = "barge"
name = "Lantern Barge"
attitude = "neutral"
[stats]
hp = 500
ship = 5
[behaviour]
initial = "moored"
states = [ { id = "moored", kind = "idle" } ]
"#;

/// Worth a level to the player who kills it (the curve's first is 100).
const SCOUT: &str = r#"format = 1
id = "scout"
name = "Rift Scout"
attitude = "neutral"
[stats]
hp = 100
ship = 2
[behaviour]
initial = "watch"
states = [ { id = "watch", kind = "idle" } ]
[rewards]
xp = 150
"#;

const PLACES: &str =
    "[point]\nhome = [8200, 8300]\n[rect]\nfield = { x = 8000, y = 8000, w = 400, h = 400 }\n";

const ARENA: &str = "\
[General]
Map = rift.lvl
[Npc]
Packs = packs/riftmode packs/dock
MaxPerArena = 3
BossReserve = 0
[Lua]
Modules = riftmode plain outsider
[riftmode]
Pen = rect:500,500,510,510
";

/// `riftmode`: its own pack is `riftmode` (no bundle carries it), it may
/// use `harbor` too, which no arena runs, and it may spawn and pay. The
/// arena's owner gives it a rectangle, `Pen`.
const RIFT_MANIFEST: &str = "id = \"riftmode\"\nname = \"Rift mode\"\nversion = \"1.0.0\"\n\
api = \"0.10.0\"\nnpc = true\nnpcs = [\"harbor\"]\nnpc_access = [\"spawn\", \"rewards\"]\n\
[[setting]]\nkey = \"Pen\"\ntype = \"region\"\nlabel = \"Pen\"\n";

/// Commands answering `probe: ` and what the call returned.
const RIFT: &str = r#"
local h, first
local function show(...)
  local out = {}
  for i = 1, select('#', ...) do out[#out + 1] = tostring((select(i, ...))) end
  return table.concat(out, ' ')
end
local function say(p, ...) server.message(p.pid, 'probe: ' .. show(...)) end
command.add('n', 'tables', function(p) say(p, type(npc), type(rpg)) end)
command.add('s', 'spawn', function(p, args)
  local id, at = args:match('^(%S+) (%S+)$')
  local x, y = at:match('^(%d+),(%d+)$')
  local a, b = npc.spawn(id, { at = x and { tonumber(x), tonumber(y) } or at })
  if a then h = a; first = first or a end
  say(p, a and a:id() or a, b)
end)
command.add('sq', 'queued spawn', function(p, args)
  local a, b = npc.spawn(args, { at = 'home', queue = true })
  say(p, a and a:pending() or a, b)
end)
command.add('h', 'handle', function(p) say(p, h:alive(), h:pid(), h:hp(), h:state(), h:pos()) end)
command.add('h1', 'first handle', function(p) say(p, first:alive(), first:pid()) end)
command.add('k', 'despawn', function(p) say(p, h:despawn()) end)
command.add('f', 'find', function(p) say(p, #npc.find({ alive = true })) end)
command.add('g', 'grant', function(p, args)
  local pid, xp = args:match('^(%d+) (%d+)$')
  say(p, rpg.grant(tonumber(pid), tonumber(xp), 'a test'))
end)
command.add('x', 'progress', function(p, args)
  local pid = tonumber(args)
  say(p, rpg.xp(pid), rpg.level(pid))
end)
command.add('q', 'quota', function(p)
  local a, b
  for _ = 1, 101 do a, b = rpg.grant(p.pid, 1, 'quota') end
  say(p, a, b)
end)
command.add('w', 'who', function(p, args)
  local q = server.player(tonumber(args))
  say(p, q and q.bot, q and q.npc)
end)
command.add('ab', 'absent', function(p)
  say(p, npc.on, npc.on_group_cleared, quest)
end)
-- one command for the 0.17.0 calls: modules add at most 16
local sp
local sps = {}
local function spawners(n)
  for _ = 1, n do
    local s = npc.spawner('drone', { region = 'field', max_alive = 1, respawn_s = 0 })
    if not s then return end
    sps[#sps + 1] = s
  end
end
-- set by `riftz rk`: the next level-up rolls the cache for its player,
-- from its handler, which a kill's rewards run inside the NPC module's step
local roll_on_level = false
local z = {
  -- npc.roll_loot: `rl <table> <pid>`; the rows, the first row, and the
  -- credits won
  rl = function(p, args)
    local t, pid = args:match('^(%S+) (%S+)$')
    local rows, why = npc.roll_loot(t, { pid = tonumber(pid) })
    if not rows then return say(p, rows, why) end
    local won = 0
    for _, r in ipairs(rows) do
      if r.won and r.kind == 'credits' then won = won + r.amount end
    end
    local r = rows[1]
    say(p, #rows, r.kind, r.amount, r.won, r.roll <= r.need, won)
  end,
  -- two rolls in one call: `rl2 <pid>`
  rl2 = function(p, args)
    local a = npc.roll_loot('cache', { pid = tonumber(args) })
    local b = npc.roll_loot('cache', { pid = tonumber(args) })
    local won = 0
    for _, rows in ipairs({ a, b }) do
      for _, r in ipairs(rows) do
        if r.won then won = won + r.amount end
      end
    end
    say(p, #a, #b, won)
  end,
  rk = function(p) roll_on_level = true; say(p, 'armed') end,
  gr = function(p, args)
    local hs, g = npc.spawn_group('drone', { at = 'home', count = tonumber(args) })
    say(p, hs and #hs or hs, g, hs and hs[1]:group(), hs and #npc.find({ group = g }))
  end,
  sp = function(p, args)
    local a, b = npc.spawner('drone', { region = args, max_alive = 1, respawn_s = 0 })
    if a then sp = a end
    say(p, a and 'started' or a, b)
  end,
  spx = function(p) say(p, sp:stop()) end,
  spl = function() sp:stop(); while true do end end,
  spd = function()
    npc.spawner('drone', { region = 'field', max_alive = 1, respawn_s = 0 })
    while true do end
  end,
  loop = function() while true do end end,
  spn = function(p) spawners(10); say(p, #sps) end,
  cnt = function(p) say(p, #sps) end,
  -- h:damage(amount, pid): `dmg <amount> [pid]`
  dmg = function(p, args)
    local amount, pid = args:match('^(%S+) ?(%S*)$')
    local ok, a, b = pcall(h.damage, h, tonumber(amount) or amount, tonumber(pid))
    if ok then say(p, a, b) else say(p, 'error', tostring(a):match('must be [%w ]+')) end
  end,
  act = function(p)
    say(p, h:set_state('rest'), h:set_state('dance'), h:say('Hold.'), h:move_to(8100, 8100),
      h:use_skill('zap'), h:set_encounter_open(true))
  end,
}
command.add('riftz', 'groups, spawners and actions', function(p, args)
  local what, rest = args:match('^(%S+) ?(.*)$')
  z[what](p, rest)
end)
-- the old version's NPCs stay when it goes; this asks to despawn its first
-- and spawn another, which a reload's new version, numbering its own from 1,
-- must not see
on('module.unload', function()
  if first then first:despawn() end
  npc.spawn('drone', { at = 'home' })
end)
-- a level-up spawns a drone and wakes it: a handler that may run inside
-- the NPC module's step (a kill's rewards)
rpg.on('level_up', function(pid, level)
  if roll_on_level then
    roll_on_level = false
    local rows, why = npc.roll_loot('cache', { pid = pid })
    server.message(pid, 'probe: level roll ' .. show(rows and #rows or rows, why))
    return
  end
  local a, b = npc.spawn('drone', { at = 'home' })
  if a then a:signal('wake') end
  server.message(pid, 'probe: level ' .. level .. ' ' .. show(a and a:id() or a, b))
end)
"#;

/// A loot table: 30 credits sure to be won, then 5 at a coin's chance.
const CACHE: &str = "drops = [\n  { credits = 30 },\n  { credits = 5, chance = 0.5 },\n]\n";

const PLAIN_MANIFEST: &str =
    "id = \"plain\"\nname = \"Plain\"\nversion = \"1.0.0\"\napi = \"0.10.0\"\n";
const PLAIN: &str = r#"
command.add('pl', 'plain', function(p) server.message(p.pid, 'probe: ' .. type(npc) .. ' ' .. type(rpg)) end)
"#;

const OUTSIDER_MANIFEST: &str =
    "id = \"outsider\"\nname = \"Outsider\"\nversion = \"1.0.0\"\napi = \"0.10.0\"\nnpc = true\n";
const OUTSIDER: &str = r#"
command.add('ou', 'outsider', function(p) server.message(p.pid, 'probe: ' .. type(npc) .. ' ' .. type(rpg)) end)
"#;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn zone_dir() -> TempDir {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("oss-lua-npc-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir(&dir).expect("a directory of this name already exists");
    let owned = TempDir(dir);
    let files: Vec<(&str, Vec<u8>)> = vec![
        (
            "conf/global.conf",
            b"[Chat]\nMessageReliable = 1\nFloodLimit = 0\n\
              [Rpg]\nXpFirst = 100\nXpGrowth = 120\nMaxLevel = 10\n\
              [Lua]\nNpcModules = riftmode plain\n"
                .to_vec(),
        ),
        (
            "conf/passwd.conf",
            b"[General]\nAllowUnknown = yes\nAllowAnyLogin = yes\n".to_vec(),
        ),
        (
            "conf/groupdef.conf",
            b"[default]\ncmd_n = 1\ncmd_s = 1\ncmd_h = 1\ncmd_k = 1\ncmd_f = 1\ncmd_g = 1\n\
              cmd_x = 1\ncmd_q = 1\ncmd_w = 1\ncmd_pl = 1\ncmd_ou = 1\ncmd_ab = 1\ncmd_sq = 1\ncmd_h1 = 1\ncmd_riftz = 1\ncmd_npcstatus = 1\nmanagenpcs\ncmd_luareload = 1\n"
                .to_vec(),
        ),
        ("conf/staff.conf", Vec::new()),
        ("arenas/(default)/arena.conf", ARENA.into()),
        ("maps/rift.lvl", oss_formats::Level::default().to_bytes()),
        ("packs/riftmode/server/npcs/drone.npc.toml", DRONE.into()),
        ("packs/riftmode/server/npcs/scout.npc.toml", SCOUT.into()),
        ("packs/riftmode/server/places.toml", PLACES.into()),
        ("packs/riftmode/server/loot/cache.toml", CACHE.into()),
        ("packs/dock/server/npcs/barge.npc.toml", BARGE.into()),
        ("packs/dock/server/loot/crate.toml", CACHE.into()),
        ("lua/riftmode/module.toml", RIFT_MANIFEST.into()),
        ("lua/riftmode/main.lua", RIFT.into()),
        ("lua/plain/module.toml", PLAIN_MANIFEST.into()),
        ("lua/plain/main.lua", PLAIN.into()),
        ("lua/outsider/module.toml", OUTSIDER_MANIFEST.into()),
        ("lua/outsider/main.lua", OUTSIDER.into()),
    ];
    for (path, data) in files {
        let p = owned.0.join(path);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, data).expect("write");
    }
    owned
}

struct H {
    zone: Zone,
    lo: Loopback,
    t: u64,
    dir: TempDir,
}

impl H {
    fn new() -> Self {
        Self::open(zone_dir())
    }

    /// Runs a zone in `dir`, as after a restart. It reports API 0.10.0,
    /// whose manifests the modules have.
    fn open(dir: TempDir) -> Self {
        let mut modules: Vec<&str> = DEFAULT_MODULES.to_vec();
        modules.extend(["extension", "lua", "items", "fake", "npc", "rpg"]);
        let mut zone = ServerBuilder::new(&dir.0)
            .modules(modules)
            .build_zone()
            .expect("zone");
        zone.res.insert(ServerApi([0, 10, 0]));
        let mut h = Self {
            zone,
            lo: Loopback::default(),
            t: 0,
            dir,
        };
        h.tick(2);
        h
    }

    fn restart(self) -> Self {
        let H { zone, dir, .. } = self;
        drop(zone);
        Self::open(dir)
    }

    fn tick(&mut self, n: u64) {
        for _ in 0..n {
            self.t += 1;
            self.zone.set_now(Ticks(self.t));
            oss_server::timers::run_due(&mut self.zone);
            self.lo.collect(&mut self.zone);
        }
    }

    /// Logs in as `name` and enters the arena in a ship.
    fn join(&mut self, name: &str) -> PlayerId {
        let p = core_mod::new_connection(&mut self.zone, ClientKind::Vie, None).expect("slot");
        let mut buf = Vec::new();
        Login {
            kind: c2s::kind::LOGIN,
            flags: 0,
            name: FixedStr::new(name.as_bytes()),
            password: FixedStr::new(b"x"),
            machine_id: 1,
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
        self.zone.handle_packet(p, &buf);
        self.tick(10);
        let mut buf = Vec::new();
        GoArena {
            ship: 0,
            x_res: 1024,
            y_res: 768,
            arena_type: -1,
            ..Default::default()
        }
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(20);
        self.chat(p);
        p
    }

    /// `p` goes into spectator mode.
    fn spec(&mut self, p: PlayerId) {
        let mut buf = Vec::new();
        c2s::SetShip { ship: 8 }.encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(3);
    }

    /// Says `text` in public chat; the chat lines `p` was sent.
    fn say(&mut self, p: PlayerId, text: &str) -> Vec<String> {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
        self.tick(3);
        self.chat(p)
    }

    fn chat(&mut self, p: PlayerId) -> Vec<String> {
        self.lo
            .take(p)
            .into_iter()
            .filter(|(d, _)| d.first() == Some(&s2c::kind::CHAT))
            .map(|(d, _)| {
                String::from_utf8_lossy(&S2CChat::decode(&d).expect("chat").0.text).into_owned()
            })
            .collect()
    }

    /// Sends `text` in public chat, with no tick after it.
    fn chat_now(&mut self, p: PlayerId, text: &str) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        self.zone.handle_packet(p, &buf);
    }

    /// Replaces the `riftmode` module's main chunk.
    fn rewrite(&self, source: &str) {
        std::fs::write(self.dir.0.join("lua/riftmode/main.lua"), source).expect("write");
    }

    /// The arena's living NPCs' ids, sorted.
    fn ids(&self, p: PlayerId) -> Vec<String> {
        let mut ids: Vec<String> = self.alive(p).into_iter().map(|n| n.0).collect();
        ids.sort();
        ids
    }

    /// The probe's answer to `text`.
    fn probe(&mut self, p: PlayerId, text: &str) -> String {
        let lines = self.say(p, text);
        lines
            .iter()
            .find_map(|l| l.strip_prefix("probe: ").map(str::to_owned))
            .unwrap_or_else(|| panic!("no probe answer to {text}: {lines:?}"))
    }

    fn arena_of(&self, p: PlayerId) -> ArenaId {
        self.zone
            .players
            .get(p)
            .and_then(|x| x.arena)
            .expect("in an arena")
    }

    /// The arena's living NPCs: (id, x, y, hp).
    fn alive(&self, p: PlayerId) -> Vec<(String, i64, i64, i64)> {
        let a = self.arena_of(p);
        npc::with(&self.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.world
                    .run(|eng| eng.summary())
                    .expect("the world is free")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|e| e["alive"] == true)
                    .map(|e| {
                        (
                            e["id"].as_str().unwrap_or_default().to_owned(),
                            e["x"].as_i64().unwrap_or(0),
                            e["y"].as_i64().unwrap_or(0),
                            e["hp"].as_i64().unwrap_or(0),
                        )
                    })
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    }

    fn prog(&self) -> std::sync::Arc<dyn Progression> {
        self.zone
            .iface::<dyn Progression>()
            .expect("the rpg module provides it")
    }
}

#[test]
fn only_an_admitted_module_with_npc_fields_has_npc_and_rpg() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?n"), "table table");
    // no `npc` or `npcs` in its manifest
    assert_eq!(h.probe(p, "?pl"), "nil nil");
    // `npc = true`, but `[Lua] NpcModules` doesn't name it, and no bundle
    // carries it
    assert_eq!(h.probe(p, "?ou"), "nil nil");
}

#[test]
fn a_spawn_goes_through_the_npc_modules_path_and_its_handle_follows_it() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    // the call answers before the host spawns: no pid, health or state yet
    // (subspace-extensions#430)
    h.tick(5);
    assert_eq!(
        h.alive(p),
        vec![("drone".to_owned(), 8200, 8300, 300)],
        "spawned at the place, with its health"
    );
    let handle = h.probe(p, "?h");
    let words: Vec<&str> = handle.split(' ').collect();
    assert_eq!(words[0], "true", "{handle}");
    let pid: u16 = words[1].parse().expect("a pid once spawned");
    assert_eq!(&words[2..], ["300", "patrol", "8200", "8300"], "{handle}");
    // its body is a bot named by its NPC id
    assert_eq!(h.probe(p, &format!("?w {pid}")), "true riftmode/drone");
    assert_eq!(h.probe(p, &format!("?w {}", p.0)), "false nil");
    assert_eq!(h.probe(p, "?f"), "1");
    assert_eq!(h.probe(p, "?k"), "true");
    h.tick(5);
    assert!(h.alive(p).is_empty(), "despawned: {:?}", h.alive(p));
    assert_eq!(h.probe(p, "?h"), "false nil nil nil nil");
    assert_eq!(h.probe(p, "?k"), "nil dead");
}

/// What waits for the NPC module's hook tap (oss-server#561) and `quest`
/// (oss-server#550) is absent, so a module can test for it.
#[test]
fn calls_not_yet_supported_are_absent() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.probe(p, "?s drone home");
    assert_eq!(h.probe(p, "?ab"), ["nil"; 3].join(" "));
}

/// The arena's living NPCs' world indices.
fn living(h: &H, p: PlayerId) -> Vec<usize> {
    let a = h.arena_of(p);
    npc::with(&h.zone, |n| {
        n.arenas.get(&a).map(|st| {
            st.world
                .run(|eng| eng.summary())
                .expect("the world is free")
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| e["alive"] == true)
                .filter_map(|e| e["npc"].as_u64())
                .map(|i| i as usize)
                .collect()
        })
    })
    .flatten()
    .unwrap_or_default()
}

/// Despawns every NPC of the arena's world through the NPC module, as
/// nothing else would.
fn despawn_all(h: &mut H, p: PlayerId) {
    let a = h.arena_of(p);
    let all = living(h, p);
    let mut npcs = npc::take(&h.zone).expect("the worlds");
    if let Some(st) = npcs.arenas.get_mut(&a) {
        for i in all {
            npc::world::despawn(&mut h.zone, a, st, i);
        }
    }
    npc::put(&mut h.zone, npcs);
    assert!(living(h, p).is_empty(), "despawned");
}

/// A group spawns whole, as one numbered group the module finds by its
/// number, and one the arena hasn't room for spawns none.
#[test]
fn a_group_spawns_whole_or_not_at_all() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz gr 2"), "2 1 1 2");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 2, "{:?}", h.alive(p));
    // MaxPerArena is 3: two more don't fit, and neither spawns
    assert_eq!(h.probe(p, "?riftz gr 2"), "nil full nil nil");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 2, "{:?}", h.alive(p));
    assert_eq!(h.probe(p, "?riftz gr 1"), "1 2 2 1");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 3, "{:?}", h.alive(p));
}

/// A group the module had room for when it called, but the world hasn't
/// when the host spawns it, makes no NPC at all, not even one despawned
/// again: the host checks the room for the whole group first. Two calls
/// before the same tick both see three places; the first group takes two.
#[test]
fn a_group_the_world_has_no_room_for_when_spawned_makes_no_npc() {
    let mut h = H::new();
    let p = h.join("Wren");
    let a = h.arena_of(p);
    for _ in 0..2 {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: b"?riftz gr 2".to_vec(),
        })
        .encode(&mut buf);
        h.zone.handle_packet(p, &buf);
    }
    h.tick(5);
    let said = h.chat(p);
    assert_eq!(said.len(), 2, "both had room when they called: {said:?}");
    assert!(
        said.iter().all(|l| !l.contains("full")),
        "both had room when they called: {said:?}"
    );
    // every NPC the world ever made, dead ones too
    let made = npc::with(&h.zone, |n| {
        n.arenas.get(&a).map(|st| {
            st.world
                .run(|eng| eng.summary())
                .expect("the world is free")
                .as_array()
                .map_or(0, Vec::len)
        })
    });
    assert_eq!(
        made,
        Some(Some(2)),
        "only the first group: {:?}",
        h.alive(p)
    );
    // the world numbers its NPCs on and never again: one of the second
    // group made and despawned would have taken the next number
    despawn_all(&mut h, p);
    h.tick(20);
    assert_eq!(h.probe(p, "?riftz gr 1").split(' ').count(), 4);
    h.tick(5);
    assert_eq!(living(&h, p), [2], "no number taken by a group not made");
}

/// A spawner spawns in its area until stopped; a point is no area.
#[test]
fn a_spawner_spawns_in_its_area_until_it_is_stopped() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz sp home"), "nil unknown");
    // the owner's rectangle is the module's alone: the world has no such area
    assert_eq!(h.probe(p, "?riftz sp riftmode:Pen"), "nil unknown");
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    let alive = h.alive(p);
    assert_eq!(alive.len(), 1, "{alive:?}");
    let (_, x, y, _) = &alive[0];
    assert!(
        (8000..8400).contains(x) && (8000..8400).contains(y),
        "in the field: {alive:?}"
    );
    // running, it fills again
    despawn_all(&mut h, p);
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "respawned: {:?}", h.alive(p));
    assert_eq!(h.probe(p, "?riftz spx"), "true");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "stopped: {:?}", h.alive(p));
}

/// A spawner's stop asked for in `module.unload` is made, when the module
/// reloads and when it stops: its number is free, and nothing else could
/// stop the world's spawner.
#[test]
fn a_spawner_stopped_in_module_unload_stops() {
    let unload = format!("{RIFT}\non('module.unload', function() if sp then sp:stop() end end)\n");
    let mut h = H::new();
    let p = h.join("Wren");
    h.rewrite(&unload);
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "{:?}", h.alive(p));
    // reloaded: the old version's unload stops it
    h.rewrite(&format!("{unload}-- a new version\n"));
    h.say(p, "?luareload riftmode");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "reloaded: {:?}", h.alive(p));
    // stopped: its unload stops the new version's
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "{:?}", h.alive(p));
    oss_server::lua::host::hold_module(&mut h.zone, "riftmode");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "stopped: {:?}", h.alive(p));
}

/// A spawner started in a call that then ends in a budget error never
/// runs, and its number is free: the arena's 32 are not used up by them.
#[test]
fn a_spawner_dropped_by_a_budget_error_frees_its_number() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.say(p, "?riftz spd");
    h.tick(20);
    assert!(h.alive(p).is_empty(), "never started: {:?}", h.alive(p));
    h.tick(100);
    // the arena's 32 are all there: ten a second, the quota's worth
    for n in [10, 20, 30, 32] {
        assert_eq!(h.probe(p, "?riftz spn"), n.to_string());
        h.tick(100);
    }
}

/// A spawner asked for and not yet started when its module is disabled
/// never starts: no stop would follow it, so nothing could stop it.
#[test]
fn a_spawner_its_module_lost_before_it_started_never_starts() {
    let mut h = H::new();
    let p = h.join("Wren");
    // asked for, then disabled for overruns, before the tick that starts it
    for text in ["?riftz sp field"].into_iter().chain(["?riftz loop"; 10]) {
        let mut buf = Vec::new();
        c2s::C2SChat(ChatBody {
            kind: chat_type::PUBLIC,
            sound: 0,
            pid: 0,
            text: text.as_bytes().to_vec(),
        })
        .encode(&mut buf);
        h.zone.handle_packet(p, &buf);
    }
    let disabled = oss_server::lua::host::module_state(&h.zone, h.arena_of(p), "riftmode")
        .is_some_and(|s| !s.running);
    assert!(disabled, "disabled for overruns");
    h.tick(20);
    assert!(h.alive(p).is_empty(), "{:?}", h.alive(p));
}

/// A module disabled for repeated overruns has its spawners stopped, as
/// one that stops does: nothing else could stop them.
#[test]
fn a_module_disabled_for_overruns_stops_its_spawners() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "{:?}", h.alive(p));
    for _ in 0..10 {
        h.say(p, "?riftz loop");
        h.tick(1);
    }
    let disabled = oss_server::lua::host::module_state(&h.zone, h.arena_of(p), "riftmode")
        .is_some_and(|s| !s.running);
    assert!(disabled, "disabled for overruns");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "{:?}", h.alive(p));
}

/// A spawner's stop is made even when the call that asked for it ends in a
/// budget error, which drops its other effects: it has freed its number.
#[test]
fn a_spawner_stop_outlives_a_budget_error() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "{:?}", h.alive(p));
    h.say(p, "?riftz spl");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "{:?}", h.alive(p));
}

/// A module spawner the world has no room for waits in the spawn queue
/// (#643), and its entry goes when it is stopped: it would keep the idle
/// world alive and be given places it never takes.
#[test]
fn a_stopped_module_spawner_leaves_the_spawn_queue() {
    let mut h = H::new();
    let p = h.join("Wren");
    let a = h.arena_of(p);
    assert_eq!(h.probe(p, "?riftz gr 3"), "3 1 1 3");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 3, "full: {:?}", h.alive(p));
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    let waiting = |h: &H| {
        npc::with(&h.zone, |n| {
            n.queue
                .iter()
                .filter(|q| {
                    q.arena == a
                        && matches!(
                            q.from,
                            npc::limits::Asker::Engine(oss_npc::engine::SpawnFrom::ModuleSpawner(
                                _
                            ))
                        )
                })
                .count()
        })
    };
    assert_eq!(waiting(&h), Some(1), "refused, it waits");
    let status = h.say(p, "?npcstatus");
    assert!(
        status
            .iter()
            .any(|l| l.contains("Spawn queue: 1 waiting:") && l.contains("drone (module spawner)")),
        "{status:?}"
    );
    assert_eq!(h.probe(p, "?riftz spx"), "true");
    h.tick(5);
    assert_eq!(waiting(&h), Some(0), "stopped, it waits no more");
}

/// A reload's new version may start as many spawners as the arena allows
/// apart from the old version's, which stop first: the old one's don't
/// count while the new one loads.
#[test]
fn a_reloaded_version_starts_spawners_in_the_old_one_s_room() {
    let mut h = H::new();
    let p = h.join("Wren");
    // ten a second, the quota's worth
    for n in [10, 20, 30] {
        assert_eq!(h.probe(p, "?riftz spn"), n.to_string());
        h.tick(100);
    }
    h.rewrite(&format!("{RIFT}\nspawners(10)\n"));
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.probe(p, "?riftz cnt"), "10", "of 32, the old 30 stopping");
}

/// A reload's old version has its spawners stopped: no module could stop
/// them otherwise.
#[test]
fn a_reload_stops_the_old_versions_spawners() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz sp field"), "started nil");
    h.tick(20);
    assert_eq!(h.alive(p).len(), 1, "{:?}", h.alive(p));
    h.rewrite(&format!("{RIFT}\n-- a new version\n"));
    h.say(p, "?luareload riftmode");
    h.tick(5);
    despawn_all(&mut h, p);
    h.tick(20);
    assert!(h.alive(p).is_empty(), "{:?}", h.alive(p));
}

/// The actions answer from the NPC's own file when called, and reach the
/// world: a state it has is entered.
#[test]
fn actions_answer_from_the_npcs_file_and_reach_the_world() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.probe(p, "?s drone home");
    h.tick(5);
    // a state it lacks, no skill zap and no [encounter]: refused (each
    // call but the last answers its first value only, as Lua lists do)
    assert_eq!(
        h.probe(p, "?riftz act"),
        "true nil true true nil nil unknown"
    );
    h.tick(5);
    let handle = h.probe(p, "?h");
    assert_eq!(handle.split(' ').nth(3), Some("rest"), "{handle}");
}

#[test]
fn a_spawn_is_refused_outside_the_modules_packs_and_for_an_unknown_npc_or_place() {
    let mut h = H::new();
    let p = h.join("Wren");
    // the arena runs `dock`, but the module's `npcs` doesn't name it
    assert_eq!(h.probe(p, "?s dock/barge 100,100"), "nil not_allowed");
    assert_eq!(h.probe(p, "?s kraken 100,100"), "nil unknown");
    assert_eq!(h.probe(p, "?s drone nowhere"), "nil unknown");
    h.tick(5);
    assert!(h.alive(p).is_empty(), "{:?}", h.alive(p));
}

/// No spawn waits for room until the spawn queue's grants reach modules
/// (oss-server#561): at the limit a queued spawn is refused as an
/// unqueued one is, and never answers a handle that would stay pending.
#[test]
fn a_queued_spawn_at_the_limit_is_refused_as_full() {
    let mut h = H::new();
    let p = h.join("Wren");
    for _ in 0..3 {
        assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
        h.tick(5);
    }
    assert_eq!(h.alive(p).len(), 3, "the arena's MaxPerArena");
    assert_eq!(h.probe(p, "?s drone home"), "nil full");
    assert_eq!(h.probe(p, "?sq drone"), "nil full");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 3);
}

#[test]
fn a_grant_is_kept_by_the_rpg_module_and_a_level_up_is_heard() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, &format!("?x {}", p.0)), "0 1");
    // 150 experience passes the first level's 100
    let lines = h.say(p, &format!("?g {} 150", p.0));
    assert!(lines.contains(&"probe: 150".to_owned()), "{lines:?}");
    h.tick(2);
    let lines = [lines, h.chat(p)].concat();
    assert!(
        lines.contains(&"probe: level 2 riftmode/drone nil".to_owned()),
        "{lines:?}"
    );
    assert_eq!(h.prog().xp(&h.zone, p), Some(150));
    assert_eq!(h.probe(p, &format!("?x {}", p.0)), "150 2");
    let mut h = h.restart();
    let p = h.join("Wren");
    assert_eq!(h.prog().xp(&h.zone, p), Some(150), "kept across a restart");
    assert_eq!(h.probe(p, &format!("?x {}", p.0)), "150 2");
}

#[test]
fn a_grant_to_an_npc_is_refused_as_a_bot() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.probe(p, "?s drone home");
    h.tick(5);
    let handle = h.probe(p, "?h");
    let pid = handle.split(' ').nth(1).expect("pid").to_owned();
    assert_eq!(h.probe(p, &format!("?g {pid} 10")), "nil bot");
}

#[test]
fn calls_past_the_action_quota_are_refused() {
    let mut h = H::new();
    let p = h.join("Wren");
    // 100 actions a second: the 101st grant of one call is over it (the
    // 100 it paid reach level 2 too)
    let lines = h.say(p, "?q");
    assert!(lines.contains(&"probe: nil quota".to_owned()), "{lines:?}");
    assert_eq!(h.prog().xp(&h.zone, p), Some(100));
}

/// A kill's rewards level the killer up inside the NPC module's step, which
/// has taken the worlds: the level-up handler's spawn and signal are made at
/// the host's next tick, on the real world, which keeps its NPCs.
#[test]
fn a_level_up_from_a_kill_spawns_and_signals_on_the_real_world() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    assert_eq!(h.probe(p, "?s scout 8400,8300"), "riftmode/scout nil");
    h.tick(5);
    assert_eq!(h.alive(p).len(), 2, "{:?}", h.alive(p));
    let a = h.arena_of(p);
    npc::with(&h.zone, |n| {
        let st = n.arenas.get_mut(&a).expect("a world");
        let scout = st
            .world
            .run(|eng| eng.summary())
            .expect("the world is free")
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["id"] == "scout")
            .and_then(|e| e["npc"].as_u64())
            .expect("the scout") as usize;
        st.world
            .run(|eng| eng.hit(scout, i64::from(p.0), None, "bullet", 1000));
    });
    h.tick(10);
    let lines = h.chat(p);
    assert!(
        lines.contains(&"probe: level 2 riftmode/drone nil".to_owned()),
        "{lines:?}"
    );
    assert_eq!(h.prog().level(&h.zone, p), 2);
    let mut ids: Vec<String> = h.alive(p).into_iter().map(|n| n.0).collect();
    ids.sort();
    assert_eq!(
        ids,
        ["drone", "drone"],
        "the first drone kept, the new one spawned"
    );
    assert_eq!(h.probe(p, "?f"), "2");
}

/// Reading `rpg.flag`'s flags before each call warns of nothing, though no
/// arena runs `harbor`, a pack the module may use, as its progress track.
#[test]
fn reading_progress_for_a_pack_no_arena_runs_warns_of_nothing() {
    let mut h = H::new();
    let p = h.join("Wren");
    let warned = warnings(|| {
        h.tick(100);
        // calls into the module read every pack it may use, harbor too
        for _ in 0..5 {
            assert_eq!(h.probe(p, &format!("?x {}", p.0)), "0 1");
        }
    });
    assert_eq!(warned, 0, "no warnings");
}

/// The warnings logged on this thread while `f` runs. One subscriber for
/// the whole run, counting each thread's own: a warning first met on a
/// thread with no subscriber would be cached as never wanted.
fn warnings(f: impl FnOnce()) -> usize {
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    thread_local! {
        static WARNS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }
    struct Warns;
    impl<S: tracing::Subscriber> Layer<S> for Warns {
        fn on_event(&self, ev: &tracing::Event<'_>, _: Context<'_, S>) {
            if *ev.metadata().level() == tracing::Level::WARN {
                WARNS.with(|w| w.set(w.get().map(|n| n + 1)));
            }
        }
    }
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let sub = tracing_subscriber::registry().with(Warns);
        tracing::subscriber::set_global_default(sub).expect("the only global subscriber");
    });
    WARNS.with(|w| w.set(Some(0)));
    f();
    WARNS.with(|w| w.take()).unwrap_or(0)
}

/// A handle's NPC is gone with its world: dropped, or dropped and built
/// anew (whose indices begin again, so its first NPC is not the old one).
#[test]
fn a_handle_is_dead_once_its_world_is_dropped_or_rebuilt() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.probe(p, "?s drone home");
    h.tick(5);
    assert!(h.probe(p, "?h1").starts_with("true "), "spawned");
    let a = h.arena_of(p);
    npc::drop_world(&mut h.zone, a);
    h.tick(5);
    assert_eq!(h.probe(p, "?h1"), "false nil", "its world dropped");
    // a new world, and a drone at its first index
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    let now = h.probe(p, "?h");
    assert!(
        now.starts_with("true "),
        "the new one: {now} {:?}",
        h.alive(p)
    );
    assert_eq!(h.probe(p, "?h1"), "false nil", "still dead");
}

#[test]
fn a_grant_to_a_player_not_in_the_arena_is_unknown() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?g 999 10"), "nil unknown");
}

/// A reload's old version goes with its handles: its `module.unload`
/// handler's despawn of its handle 1 is not made, so neither its drone nor
/// the new version's own handle 1 (a scout its main chunk spawns) goes.
#[test]
fn a_reloads_unload_changes_no_npc() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    h.rewrite(&format!("{RIFT}\nnpc.spawn('scout', {{ at = 'home' }})\n"));
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.ids(p), ["drone", "scout"]);
    // the new version finds only its own scout: the old version's unload
    // answered from its own view, so none of its spawns is pending here
    assert_eq!(h.probe(p, "?f"), "1");
}

/// Loads a version of `riftmode` whose `module.unload` says what its first
/// handle's `hp()` reads (and leaves it be: the base unload despawns it),
/// spawns a drone, and hits it for 50 in the world, which no call of the
/// module sees. The drone has 250 left.
fn a_drone_hit_unseen(h: &mut H, p: PlayerId) {
    let pid = p.0;
    let base = RIFT.replace("if first then first:despawn() end", "");
    h.rewrite(&format!(
        "{base}\non('module.unload', function()\n  \
         server.message({pid}, 'probe: unload ' .. tostring(first and first:hp()))\n\
         end)\n"
    ));
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    assert!(h.probe(p, "?h1").starts_with("true "), "spawned");
    hit(h, p, "drone", 50);
    h.tick(2);
    assert_eq!(h.alive(p)[0].3, 250, "the world has the hit");
    h.chat(p);
}

/// Hits the arena's NPC `id` for `amount`, by `p`, in the world itself.
fn hit(h: &mut H, p: PlayerId, id: &str, amount: i64) {
    let a = h.arena_of(p);
    npc::with(&h.zone, |n| {
        let st = n.arenas.get_mut(&a).expect("a world");
        let npc = st
            .world
            .run(|eng| eng.summary())
            .expect("the world is free")
            .as_array()
            .into_iter()
            .flatten()
            .find(|e| e["id"] == id)
            .and_then(|e| e["npc"].as_u64())
            .expect("the npc") as usize;
        st.world
            .run(|eng| eng.hit(npc, i64::from(p.0), None, "bullet", amount));
    });
}

/// What the old version's unload said, of the lines `p` was sent.
fn unload_said(lines: &[String]) -> Vec<&String> {
    lines
        .iter()
        .filter(|l| l.starts_with("probe: unload"))
        .collect()
}

/// A reload's old version answers its `module.unload` from its own NPC
/// view brought up to date first (#594): a hit its NPC took since the
/// version's last call, which no call saw, is what its handle reads.
#[test]
fn a_reloads_unload_reads_its_handles_as_they_are_now() {
    let mut h = H::new();
    let p = h.join("Wren");
    a_drone_hit_unseen(&mut h, p);
    let lines = h.say(p, "?luareload riftmode");
    assert_eq!(unload_said(&lines), ["probe: unload 250"], "{lines:?}");
}

/// The same when the new version gives up NPC access: the old version's
/// view is still brought up to date before its unload.
#[test]
fn a_reload_that_drops_npc_access_still_refreshes_the_old_view() {
    let mut h = H::new();
    let p = h.join("Wren");
    a_drone_hit_unseen(&mut h, p);
    std::fs::write(
        h.dir.0.join("lua/riftmode/module.toml"),
        "id = \"riftmode\"\nname = \"Rift mode\"\nversion = \"1.1.0\"\napi = \"0.10.0\"\n",
    )
    .expect("write");
    h.rewrite("-- no NPC access\n");
    let lines = h.say(p, "?luareload riftmode");
    assert_eq!(unload_said(&lines), ["probe: unload 250"], "{lines:?}");
}

/// A module that stops reads its NPC view brought up to date in its
/// `module.unload` too.
#[test]
fn a_stopping_modules_unload_reads_its_handles_as_they_are_now() {
    let mut h = H::new();
    let p = h.join("Wren");
    a_drone_hit_unseen(&mut h, p);
    oss_server::lua::host::hold_module(&mut h.zone, "riftmode");
    h.tick(3);
    let lines = h.chat(p);
    assert_eq!(unload_said(&lines), ["probe: unload 250"], "{lines:?}");
}

/// A player who leaves the arena leaves no damage dealt in its NPC state
/// (#594), so a pid used again inherits no kill credit or loot share.
#[test]
fn a_player_who_leaves_takes_their_damage_dealt() {
    let mut h = H::new();
    let p = h.join("Wren");
    let stays = h.join("Moss");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    hit(&mut h, p, "drone", 50);
    hit(&mut h, stays, "drone", 20);
    h.tick(2);
    let a = h.arena_of(p);
    let dealt = |h: &H| -> Vec<i64> {
        npc::with(&h.zone, |n| {
            n.arenas.get(&a).map(|st| {
                st.damage
                    .values()
                    .flat_map(|by| by.keys().copied())
                    .collect()
            })
        })
        .flatten()
        .unwrap_or_default()
    };
    assert_eq!(dealt(&h), [i64::from(p.0), i64::from(stays.0)]);
    h.zone.handle_packet(p, &[c2s::kind::LEAVE_ARENA]);
    h.tick(2);
    assert_eq!(dealt(&h), [i64::from(stays.0)], "only who stays");
}

/// A reload that fails keeps the old version and its handles, and the
/// failed chunk's spawn (its own handle 1) is not made onto the old one.
#[test]
fn a_failed_reload_spawns_nothing_and_keeps_the_old_handles() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.probe(p, "?s drone home");
    h.tick(5);
    let before = h.probe(p, "?h1");
    assert!(before.starts_with("true "), "{before}");
    h.rewrite("npc.spawn('scout', { at = { 8400, 8300 } })\nerror('broken')\n");
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.ids(p), ["drone"], "no scout");
    assert_eq!(h.probe(p, "?h1"), before, "the old handle unchanged");
}

/// A spawn asked for in the tick a reload comes is not made: its handle
/// went with the old version.
#[test]
fn a_spawn_before_a_reload_is_not_made() {
    let mut h = H::new();
    let p = h.join("Wren");
    h.chat_now(p, "?s drone home");
    h.chat_now(p, "?luareload riftmode");
    h.tick(5);
    let lines = h.chat(p);
    assert!(
        lines.contains(&"probe: riftmode/drone nil".to_owned()),
        "asked: {lines:?}"
    );
    assert!(h.ids(p).is_empty(), "{:?}", h.ids(p));
}

/// A module that fails to load spawns nothing, though its chunk asked
/// before the error.
#[test]
fn a_module_that_fails_to_load_spawns_nothing() {
    let h = H::new();
    h.rewrite("npc.spawn('scout', { at = 'home' })\nerror('broken')\n");
    let mut h = h.restart();
    let p = h.join("Wren");
    h.tick(5);
    assert!(h.ids(p).is_empty(), "{:?}", h.ids(p));
}

/// A feature bundle's pack, installed as `features/<id>/<version>`, is the
/// pack `<id>` to a module, as it is to the NPC module.
#[test]
fn an_installed_bundles_pack_is_named_by_its_feature_id() {
    let dir = zone_dir();
    let conf = dir.0.join("arenas/(default)/arena.conf");
    let arena = ARENA.replace(
        "Packs = packs/riftmode packs/dock",
        "Packs = packs/riftmode packs/dock features/harbor/1.0.0",
    );
    std::fs::write(&conf, arena).expect("write");
    let npc = dir
        .0
        .join("features/harbor/1.0.0/server/npcs/skiff.npc.toml");
    std::fs::create_dir_all(npc.parent().expect("parent")).expect("mkdir");
    std::fs::write(npc, DRONE.replace("id = \"drone\"", "id = \"skiff\"")).expect("write");
    let mut h = H::open(dir);
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?s harbor/skiff 8400,8300"), "harbor/skiff nil");
    h.tick(5);
    assert_eq!(h.ids(p), ["skiff"]);
}

/// A pack folder whose name is no pack id is read for no module (#594): the
/// NPC module names it `npc`, its fallback, so a module that may use a pack
/// `npc` would otherwise take every such folder's NPCs as its own.
#[test]
fn a_folder_named_no_pack_id_gives_a_module_no_npcs() {
    let dir = zone_dir();
    let conf = dir.0.join("arenas/(default)/arena.conf");
    let arena = ARENA.replace(
        "Packs = packs/riftmode packs/dock",
        "Packs = packs/riftmode packs/dock packs/Odd_Pack",
    );
    std::fs::write(&conf, arena).expect("write");
    let npc = dir.0.join("packs/Odd_Pack/server/npcs/skiff.npc.toml");
    std::fs::create_dir_all(npc.parent().expect("parent")).expect("mkdir");
    std::fs::write(npc, DRONE.replace("id = \"drone\"", "id = \"skiff\"")).expect("write");
    // riftmode may use a pack `npc` too
    std::fs::write(
        dir.0.join("lua/riftmode/module.toml"),
        RIFT_MANIFEST.replace("npcs = [\"harbor\"]", "npcs = [\"harbor\", \"npc\"]"),
    )
    .expect("write");
    // the folder is warned of once, not at every read (each load and
    // reload of a module reads the packs); no other test names it
    let mut opened = None;
    let first = warnings(|| {
        let mut h = H::open(dir);
        let p = h.join("Wren");
        opened = Some((h, p));
    });
    let (mut h, p) = opened.expect("opened");
    assert!(first >= 1, "warned of");
    let again = warnings(|| {
        h.say(p, "?luareload riftmode");
        h.say(p, "?luareload riftmode");
    });
    assert_eq!(again, 0, "not again");
    assert_eq!(h.probe(p, "?s npc/skiff 8400,8300"), "nil unknown");
    // its own pack is read as before
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    assert_eq!(h.ids(p), ["drone"]);
}

/// `h:damage` (lua-server-api 0.18.0) is the engine's `damage` host call:
/// without a player it takes health and credits no one; with one it is
/// their hit; a spectator's or a bot's `pid` is refused, and an amount that
/// isn't an integer of 1 or more is a runtime error.
#[test]
fn h_damage_is_the_engines_damage_call() {
    let mut h = H::new();
    let p = h.join("Wren");
    let q = h.join("Sable");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 300);

    assert_eq!(h.probe(p, "?riftz dmg 40"), "true nil");
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 260, "no armour or multiplier");
    assert_eq!(h.probe(p, &format!("?riftz dmg 60 {}", p.0)), "true nil");
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 200);

    // the NPC's own body is a bot
    let body = h.probe(p, "?h");
    let bot = body.split(' ').nth(1).expect("its pid").to_owned();
    assert_eq!(h.probe(p, &format!("?riftz dmg 10 {bot}")), "nil bot");
    // a spectator is no living player
    h.spec(q);
    assert_eq!(h.probe(p, &format!("?riftz dmg 10 {}", q.0)), "nil unknown");
    assert_eq!(h.probe(p, "?riftz dmg 10 9999"), "nil unknown");
    for bad in ["0", "1.5", "x"] {
        let said = h.probe(p, &format!("?riftz dmg {bad}"));
        assert!(said.starts_with("error must be "), "{bad}: {said}");
    }
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 200, "none of those took health");
}

/// `h:damage` with a player pays them, so it needs `rewards`; without a
/// player `spawn` is enough.
#[test]
fn h_damage_for_a_player_needs_rewards() {
    let mut h = H::new();
    let p = h.join("Wren");
    std::fs::write(
        h.dir.0.join("lua/riftmode/module.toml"),
        RIFT_MANIFEST.replace("\"spawn\", \"rewards\"", "\"spawn\""),
    )
    .expect("write");
    h.say(p, "?luareload riftmode");
    h.tick(5);
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    assert_eq!(
        h.probe(p, &format!("?riftz dmg 10 {}", p.0)),
        "nil not_allowed"
    );
    assert_eq!(h.probe(p, "?riftz dmg 10"), "true nil");
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 290);
}

/// A kill by `h:damage` with a player is theirs: the scout's experience
/// levels them. One with no player is credited to no one.
#[test]
fn h_damage_credits_its_player_and_no_one_without_one() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?s scout 8400,8300"), "riftmode/scout nil");
    h.tick(5);
    assert_eq!(h.probe(p, "?riftz dmg 100"), "true nil");
    h.tick(10);
    assert!(h.alive(p).is_empty(), "killed");
    assert_eq!(h.prog().level(&h.zone, p), 1, "no one's kill");

    assert_eq!(h.probe(p, "?s scout 8400,8300"), "riftmode/scout nil");
    h.tick(5);
    assert_eq!(h.probe(p, &format!("?riftz dmg 100 {}", p.0)), "true nil");
    h.tick(10);
    assert_eq!(h.prog().level(&h.zone, p), 2, "Wren's kill");
}

/// `p`'s credits.
fn money(h: &H, p: PlayerId) -> u32 {
    oss_server::modules::items::money(&h.zone, p).expect("a wallet")
}

/// The credits `rl` says were won, from its answer.
fn won_of(answer: &str) -> u32 {
    answer
        .rsplit(' ')
        .next()
        .and_then(|w| w.parse().ok())
        .expect("credits won")
}

#[test]
fn npc_roll_loot_rolls_at_once_and_pays_at_the_next_tick() {
    let mut h = H::new();
    let p = h.join("Wren");
    let before = money(&h, p);
    // the command runs when its chat arrives; the pay waits for a tick
    h.chat_now(p, &format!("?riftz rl cache {}", p.0));
    assert_eq!(money(&h, p), before, "not paid while the call runs");
    h.tick(3);
    let answer = h
        .chat(p)
        .iter()
        .find_map(|l| l.strip_prefix("probe: ").map(str::to_owned))
        .expect("an answer");
    assert!(
        answer.starts_with("2 credits 30 true true "),
        "two rows, the first sure to be won: {answer}"
    );
    let won = won_of(&answer);
    assert!(won == 30 || won == 35, "{answer}");
    assert_eq!(money(&h, p), before + won, "what was won is paid");
    // a spectator in the arena may be paid too
    h.spec(p);
    let answer = h.probe(p, &format!("?riftz rl riftmode/cache {}", p.0));
    assert!(answer.starts_with("2 credits 30 true true "), "{answer}");
    h.tick(2);
    assert_eq!(money(&h, p), before + won + won_of(&answer));
}

#[test]
fn npc_roll_loot_refuses_an_unknown_table_a_bot_and_a_player_not_here() {
    let mut h = H::new();
    let p = h.join("Wren");
    let q = h.join("Moss");
    let before = money(&h, q);
    assert_eq!(
        h.probe(p, &format!("?riftz rl nothing {}", q.0)),
        "nil unknown"
    );
    // a usable pack without the table, and a pack the module may not use
    assert_eq!(
        h.probe(p, &format!("?riftz rl harbor/cache {}", q.0)),
        "nil unknown"
    );
    assert_eq!(
        h.probe(p, &format!("?riftz rl dock/crate {}", q.0)),
        "nil unknown"
    );
    assert_eq!(h.probe(p, "?riftz rl cache 999"), "nil unknown");
    h.probe(p, "?s drone home");
    h.tick(5);
    let bot = h
        .probe(p, "?h")
        .split(' ')
        .nth(1)
        .expect("a pid")
        .to_owned();
    assert_eq!(h.probe(p, &format!("?riftz rl cache {bot}")), "nil bot");
    h.tick(2);
    assert_eq!(money(&h, q), before, "nothing paid");
}

#[test]
fn npc_roll_loot_needs_rewards() {
    let mut h = H::new();
    std::fs::write(
        h.dir.0.join("lua/riftmode/module.toml"),
        RIFT_MANIFEST.replace("\"spawn\", \"rewards\"", "\"spawn\""),
    )
    .expect("write");
    let p = h.join("Wren");
    h.say(p, "?luareload riftmode");
    h.tick(5);
    let before = money(&h, p);
    assert_eq!(
        h.probe(p, &format!("?riftz rl cache {}", p.0)),
        "nil not_allowed"
    );
    h.tick(2);
    assert_eq!(money(&h, p), before);
}

#[test]
fn npc_roll_loot_from_a_kill_s_level_up_rolls_inside_the_step() {
    let mut h = H::new();
    let p = h.join("Wren");
    assert_eq!(h.probe(p, "?riftz rk"), "armed");
    h.probe(p, "?s scout home");
    h.tick(5);
    let before = money(&h, p);
    // the scout's kill gives the level: its handler runs in the step
    hit(&mut h, p, "scout", 100_000);
    h.tick(10);
    let lines = h.chat(p);
    assert!(
        lines.contains(&"probe: level roll 2 nil".to_owned()),
        "the roll is made while the worlds are taken: {lines:?}"
    );
    assert!(money(&h, p) >= before + 30, "and paid after");
}

/// The pay checks the player is the one the roll answered for, still in the
/// arena, as `rpg.grant`'s does: here their id is another's by the tick (a
/// leave and a login in between, which the zone applies later than the pay).
#[test]
fn npc_roll_loot_is_not_paid_to_another_player_with_the_id() {
    let mut h = H::new();
    let p = h.join("Wren");
    let q = h.join("Moss");
    let before = money(&h, q);
    h.chat_now(p, &format!("?riftz rl cache {}", q.0));
    h.zone.players.get_mut(q).expect("Moss").name = "Fern".to_owned();
    h.tick(3);
    let answer = h
        .chat(p)
        .iter()
        .find_map(|l| l.strip_prefix("probe: ").map(str::to_owned))
        .expect("an answer");
    assert!(answer.starts_with("2 credits 30 "), "rolled: {answer}");
    assert_eq!(money(&h, q), before, "not paid to another");
}

#[test]
fn two_rolls_in_one_tick_are_paid_and_shown_apart() {
    let mut h = H::new();
    let p = h.join("Wren");
    let before = money(&h, p);
    let lines = h.say(p, &format!("?riftz rl2 {}", p.0));
    let answer = lines
        .iter()
        .find_map(|l| l.strip_prefix("probe: "))
        .expect("an answer");
    let won = won_of(answer);
    assert!(answer.starts_with("2 2 "), "{answer}");
    h.tick(2);
    let lines = [lines, h.chat(p)].concat();
    let shown: Vec<&String> = lines.iter().filter(|l| l.starts_with("cache: ")).collect();
    assert_eq!(shown.len(), 2, "one loot line for each roll: {lines:?}");
    assert_eq!(money(&h, p), before + won, "both paid");
}

#[test]
fn h_damage_for_a_player_is_not_made_for_another_with_the_id() {
    let mut h = H::new();
    let p = h.join("Wren");
    let q = h.join("Moss");
    assert_eq!(h.probe(p, "?s drone home"), "riftmode/drone nil");
    h.tick(5);
    assert_eq!(h.alive(p)[0].3, 300);
    h.chat_now(p, &format!("?riftz dmg 40 {}", q.0));
    h.zone.players.get_mut(q).expect("Moss").name = "Fern".to_owned();
    h.tick(3);
    assert_eq!(h.alive(p)[0].3, 300, "not made: the id is another's");
    h.zone.players.get_mut(q).expect("Moss").name = "Moss".to_owned();
    assert_eq!(h.probe(p, &format!("?riftz dmg 40 {}", q.0)), "true nil");
    h.tick(3);
    assert_eq!(h.alive(p)[0].3, 260, "made for the player who asked");
}
