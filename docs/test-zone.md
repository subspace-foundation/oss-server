# Test zone runbook

This is how to run the Open SubSpace template as a public test zone. It covers the
vanilla zone, the three example packs, a browser page for players who don't
install a client, and [matchmaking](#matchmaking). Everything it needs is in [`deploy/test-zone/`](../deploy/test-zone):

| File | What it is |
|---|---|
| `prepare-zone.sh` | Writes the zone directory. It takes the bundled zone, puts it on its own port, offers the pack zips you give it and writes the extension settings out. |
| `oss-test-zone.service` | The zone as a systemd service. It has its own user and directory, `/var/lib/oss-test-zone`. |
| `gateway/` | The browser gateway. It carries a WebTransport session from the page to the zone's UDP port. It is copied from [subspace-browser-client](https://github.com/subspace-foundation/subspace-browser-client) 0.1.0 and lightly edited (see the top of `gateway.py`). |
| `fetch-play.sh`, `play/config.json` | The config the page starts from, and a fallback page: the classic-protocol browser client's release, checked against a pinned SHA-256. The page to use is oss-client's own browser build (`web/build.sh`; step 4). |
| `Caddyfile` | Serves the page over HTTPS. |
| `local-test.sh` | Runs all of it on one machine, before any deploy. |

Nothing in the kit starts by itself, and nothing in it names a real host. The examples use
`test.example.org`; put your own host name in the places marked EDIT.

## Ports

These are chosen so the kit sits beside a zone already on the default ports:

| Port | What |
|---|---|
| UDP 5400 | the game (desktop clients, and the gateway's side) |
| UDP 5401 | pings and population (always the game port + 1) |
| TCP 5400 | the chat protocol (`chatnet`); leave it closed in the firewall unless you want chat bots |
| UDP 4543 | the browser gateway (WebTransport) |
| TCP 443 | the page (Caddy) |

Open UDP 5400, 5401 and 4543 in the host firewall *and* in the provider's firewall. They
are UDP, not TCP.

## Try it locally first

You need an oss-server checkout (with oss-core beside it at `oss-core.rev`), an oss-client
checkout for the packs and the clients, Python 3.10 or newer, and desktop Chrome or Edge.

```sh
cargo build --release -p oss-server                 # in oss-server
cargo build --release -p oss-bot -p oss-client      # in oss-client
deploy/test-zone/local-test.sh --packs ../oss-client/examples \
    --bot ../oss-client/target/release/oss-bot
```

It starts the zone on `127.0.0.1:5400` and the gateway on UDP 4543 with a self-signed
certificate. It also serves the page on <http://localhost:8000/play/>, with `config.json`
pointed at both and carrying the certificate's hash. A bot then checks that it can log in,
reach the arena and get every pack. Then:

The script prints the zone password; any name logs in with it. With `--open` the zone is open
(see *An open zone* below): a new name logs in with any password and keeps it.

- **Desktop:** `oss-client --server 127.0.0.1:5400 --name <name> --password <zone password>`.
  The client offers its extensions, gets the three packs (Esc, then P lists them) and
  flies with extended positions (F12's net graph shows `POS_EXT`).
- **Browser:** open <http://localhost:8000/play/>, type a name and the zone password, and
  press Enter.

Ctrl-C stops all of it. `--seconds 30` checks and stops on its own instead.

## Install

These steps are for a Linux server with systemd, as root. **Run them only when the owner
says to deploy.**

**1. The binary.** Build it where oss-core sits beside oss-server, at the commit in
`oss-core.rev`:

```sh
cargo build --release -p oss-server
install -D -m 0755 target/release/oss-server /opt/oss-test-zone/bin/oss-server
```

**2. The user and the zone.** Run these from the oss-server checkout, with an oss-client
checkout beside it for the packs:

```sh
useradd --system --home-dir /var/lib/oss-test-zone --shell /usr/sbin/nologin oss-test-zone
install -d -m 0750 -o oss-test-zone -g oss-test-zone /var/lib/oss-test-zone
deploy/test-zone/prepare-zone.sh --server /opt/oss-test-zone/bin/oss-server \
    --packs ../oss-client/examples /var/lib/oss-test-zone/zone
chown -R oss-test-zone:oss-test-zone /var/lib/oss-test-zone
```

The zone has these settings:

- **Logins:** as in the bundled zone. On its first start, the zone makes one zone password,
  logs it (`journalctl -u oss-test-zone | grep password=`) and keeps it in
  `conf/passwd.conf` as `ZonePassword`. Players log in with any name and that password, so
  publish it beside the address. It doesn't authenticate anyone, so nobody gets a staff
  group from it. For staff, list a name in `[Users]` (append the line
  `deploy/test-zone/passwd-hash.sh <name>` prints) and give it a group in `conf/staff.conf`. Don't set `AllowAnyLogin` on a public zone: the
  zone warns against it at every start. For real accounts, run the bundled `oss-biller`
  with registration (see `[Billing]` in `conf/global.conf`).
- **The official game modes:** the zone `prepare-zone.sh` writes (with `oss-server
  --init-zone`) keeps the example modules of Capture the flag, Hold the base, Duel, Base duel
  and Escort in `examples/lua/`, not `lua/`, so those features install from the site.
  A zone written before oss-server#261 has them in `lua/ctf`, `lua/hold-base`, `lua/duel`,
  `lua/base-duel` and `lua/escort`. There the install is refused with `module_taken`: delete
  `lua/<id>/` before installing the feature (first take its name out of any arena's
  `[Lua] Modules`).
- **The official modes' packs:** `prepare-zone.sh --packs` offers every zip in the folder
  zone-wide except the packs those features ship: `foundation.ctf-hud`,
  `foundation.hold-base-hud`, `foundation.escort-hud`, `foundation.round-hud` and
  `foundation.time-trial`. It names the ones it left out in one line. Each feature brings
  its own pinned version of its pack, and the zone refuses a feature whose pack it already
  offers zone-wide at another version (`pack_conflict`, oss-server#265), because a player
  would otherwise run both. To try a HUD without its feature, pass
  `--offer-feature-packs` (to `prepare-zone.sh` or `local-test.sh`). A zone made before
  oss-server#268 offers them: take those entries out of `[Packs] Optional` in
  `conf/global.conf` (then restart it) before installing the feature.
- **An open zone:** `prepare-zone.sh --open`, or `deploy/test-zone/open-zone.sh <zone dir>`
  on a zone that already exists (then restart it), removes the zone password and sets
  `RegisterUnknown = yes` in `conf/passwd.conf`. Anyone then picks a name and a password and
  plays. The first login under a new name writes that password into `[Users]`, so from then
  on the name needs it, as on a zone with accounts. Names already in `[Users]` keep their own
  passwords, and the zone's data stays as it was. The zone never registers a staff name, an
  empty password or a name ending in a space; it refuses those logins instead. So the script
  refuses while `staff.conf` names someone with no `[Users]` entry, who could not log in
  afterwards. Give them a password first: append the line `deploy/test-zone/passwd-hash.sh <name>`
  prints to `conf/passwd.conf` (`?passwd` can't do it: it needs the player to be authenticated
  already). If you use `?set_local_password` instead, know that it stores the password the player logged in
  with: on a zone with a zone password that is the zone password, so the staff member must type
  `?passwd <their own>` right after, or anyone who knows the zone password can log in as them. Passwords are kept as ASSS's `passwd.conf` keeps them (an unsalted MD5),
  so a zone that wants stronger storage runs `oss-biller --registration auto` instead.
  `open-zone.sh --check <zone dir>` says whether a zone is open.
- **Packs:** all three example packs are offered as optional, and none is required, so
  classic clients play too.
- **Extensions:** POS_EXT, position_rate (with its cap of 32 fast recipients), max_datagram
  and compress are on, at oss-server's defaults. They are written out under `[Extensions]`
  so you can turn any of them off.
- **Command discovery:** the bundled `modules.conf` loads `cmdlist`, so a client that offers
  `commands` can ask for the commands its player may use. Take `cmdlist` out to turn it off.
- **Ship visuals:** the bundled `modules.conf` loads `shipvisual`, which tells clients that
  offer `ship_visual` (spec page `ship-visual`) about a ship's radius and pack sprite. It does
  nothing until an arena has a `[ShipVisual]` section. To show one bigger ship, pass
  `--ship-visual "Javelin 28 example.big-ship:1"` to `prepare-zone.sh` (or `local-test.sh`):
  it writes `[ShipVisual] JavelinRadius` and `JavelinSheet`, and the same `[Javelin] Radius`,
  in `arenas/(default)/arena.conf`. Every Javelin then collides at 28 pixels, and clients
  holding the `example.big-ship` pack (in oss-client's `examples/`) draw its ship sheet 1. Clients without the pack draw
  the stock Javelin; classic clients also use the 28-pixel radius, from the settings.
- **Items and shop:** the bundled `modules.conf` loads `items` (money, items per ship hull,
  and a shop; spec page `shop`), with a small sample catalogue in `conf/items.conf`. It does
  nothing until an arena attaches it: add `items` to `[Modules] AttachModules` in that
  arena's `arena.conf`. Players there use `?shop`, `?buy`, `?sell`, `?money`, `?iteminfo`
  and `?shipitems`, or a shop pack (`[Items] Pack`, default `example.shop`). Money and
  hulls are kept in the persist database. Two sample items are abilities (a repair and a
  blink); players use them with `?use` or the pack, only in arenas that set
  `[Items] Abilities = 1`.
- **Rewards:** `rewards` (also loaded) pays money and experience into that wallet for kills,
  flag pickups and wins, goals and time online, with amounts set per arena in `[Rewards]`
  (all 0 by default; see `global.conf`). Attach it next to `items`. Staff use `?give`,
  `?giveexp`, `?setmoney` and `?showmoney`; every change is a ledger row. A shop pack
  holder (shop 0.2.0) sees their experience in every inventory update and is told why
  their wallet moved: a reward notice with the change as made and its reason (a kill,
  time online, an objective, or staff), then the new totals. Buying, selling and using
  send no notice, and classic clients see no change.
- **Directory:** the zone announces itself to no directory server.

**3. The zone service.**

```sh
cp deploy/test-zone/oss-test-zone.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now oss-test-zone
```

**4. The page.** Install Caddy, put `deploy/test-zone/Caddyfile` in `/etc/caddy/Caddyfile`
(or add its block) with your host name. The block also serves the zone's `webstatus` (arenas,
players and public chat, read-only) at `/play/api/`; `prepare-zone.sh` turns it on, and
[webstatus.md](webstatus.md) has the details. Then run:

```sh
web/build.sh /var/www/oss-test-zone/play     # in an oss-client checkout (see its web/README.md)
```

That is oss-client's own browser build. It needs Rust's `wasm32-unknown-unknown` target and
`wasm-bindgen-cli`; build it on any machine and copy the folder. Without them,
`deploy/test-zone/fetch-play.sh /var/www/oss-test-zone/play` fetches an older page instead: the
classic-protocol client's release, checked against a pinned SHA-256.

Edit `/var/www/oss-test-zone/play/config.json`: set `zone` to `<host>:5400` and `gateway` to
`https://<host>:4543/play/transport`. Leave `certHash` empty. Then reload Caddy with
`systemctl reload caddy`. Caddy gets the certificate itself.

**5. The gateway.**

```sh
install -d /opt/oss-test-zone/gateway
cp deploy/test-zone/gateway/gateway.py deploy/test-zone/gateway/requirements.txt /opt/oss-test-zone/gateway/
python3 -m venv /opt/oss-test-zone/gateway/.venv
/opt/oss-test-zone/gateway/.venv/bin/pip install -r /opt/oss-test-zone/gateway/requirements.txt
cp deploy/test-zone/gateway/oss-test-zone-gateway.service /etc/systemd/system/
```

Edit the unit's two EDIT lines: the page's origin (`https://<host>`) and the path of Caddy's
certificate for that host. Then run:

```sh
systemctl daemon-reload
systemctl enable --now oss-test-zone-gateway
```

The gateway reads the certificate when it starts. Restart it after Caddy renews the
certificate, which Caddy does about every 60 days.

## Run it

| To | Run |
|---|---|
| start | `systemctl start oss-test-zone oss-test-zone-gateway` |
| stop | `systemctl stop oss-test-zone-gateway oss-test-zone` |
| restart the zone | `systemctl restart oss-test-zone` (players are disconnected and reconnect) |
| see the state | `systemctl status oss-test-zone oss-test-zone-gateway` |
| logs | `journalctl -u oss-test-zone -f`, `journalctl -u oss-test-zone-gateway -f` |

**Update the zone:** pull and build as in step 1, `install` the new binary over the old one,
then `systemctl restart oss-test-zone`. The zone directory (settings, scores, the zone's
OpenSec key in `data/`) is kept.

**Update a pack:** copy its zip to `/var/lib/oss-test-zone/zone/packs/<pack id>-<version>.zip`,
put the new version in `[Packs] Optional` in `conf/global.conf`, and restart the zone.
To send it signed, put its signature file beside it as `<pack id>-<version>.pack.sig`
before the restart. The zone reads that file when it first loads the pack, so adding,
replacing or removing one beside a pack already loaded takes a restart too.

**Update the browser page:** run oss-client's `web/build.sh` into the page folder again
(or, for the fallback page, change `VERSION` and `SHA256` in `fetch-play.sh` and run it).
Your `config.json` is kept.

## How players connect

Every player needs the zone password (see *Install*, step 2), unless the zone is open: then
players pick any name and a password, and keep the name with that password.

- **Desktop:** an Open SubSpace client connects to `<host>:5400`. Continuum and other
  classic clients can connect to the same address and play without the packs.
- **Browser:** players open `https://<host>/play/` in desktop Chrome, Edge or Firefox
  (WebTransport, and WebGPU or WebGL2). oss-client's browser build loads the zone's packs
  without their scripts and has no sound yet, so packs that are only graphics or settings
  (Big Ship, Lighting) work there and scripted ones do not. (The fallback page is the
  classic-protocol client: no packs or extensions.)
- The gateway carries datagrams of up to 1152 bytes each way, so both VIE and OpenSec fit,
  and packs download in larger slices. It tells the browser client so in the endpoint record
  it sends first, and the client offers the zone that size as `max_datagram`, or its browser's
  own WebTransport datagram limit if that is smaller. A client from before oss-client #529
  can't read that record, so serve this gateway only with a client that can.

Every browser player reaches the zone from the gateway's address (`127.0.0.1` here). IP bans
and per-IP limits therefore treat them all as one player.

## Owner settings and scripts

`prepare-zone.sh` turns on what arena owners can change from a site, so the test zone can try
it (see [arenaown.md](arenaown.md)). In `conf/global.conf`:

```ini
[Arenas]
OwnerWrites = settings, scripts, timers
OwnerScripts = on
OwnerSettings = all, Ship1:InitialSpeed int 0 5000, Flag:FlagDropOnDeath bool, Soccer:Mode choice 0|1|2|3
```

It also loads the `arenaown` module in `conf/modules.conf`, which these need and which the
bundled zone leaves commented out. Owners reach these through the zone link, once the zone is
linked to a site.

- `OwnerSettings = all` opens every setting that isn't locked (see
  [arenaown.md](arenaown.md#every-setting)), each as text; the three typed entries after it keep
  their types and come first. For a zone of your own, list only the settings you want owners to
  change. A feature op that adds a module to an arena clears the module's section there first,
  so keys an owner wrote into it beforehand never reach the module; a module named in an owned
  arena by hand starts with a warning in the log naming any such keys.
- **To stop owner scripts at once,** staff with `cmd_ownerscripts` (`smod` and above in the
  bundled zone) type `?ownerscripts off`, or `?ownerscripts off <arena>` for one arena. That
  lasts until `?ownerscripts on` or a restart. `?ownerscripts` lists them. The zone-wide forms
  need a zone-wide group; an arena's own staff may stop only the arena they are in, and never
  lift a stop that zone-wide staff set.
- **To keep them off,** set `OwnerScripts = off`, or take `scripts` off `OwnerWrites`. The zone
  reads `global.conf` again when it changes, and stops them without a restart.
- To turn owner writes off altogether, empty `OwnerWrites`, or put `;` before `arenaown` in
  `conf/modules.conf` and restart the zone.

## Matchmaking

The [`matchmaking`](matchmaking.md) module is off in the bundled zone. To try queued, rated
matches on the test zone, with Escort as a second game mode:

1. **The module:** add `matchmaking` on a line of its own in `conf/modules.conf`.
2. **The queues,** in `conf/global.conf`. Short times make a trial quicker:

   ```ini
   [Matchmaking]
   Queues = 2v2, escort-2v2
   ArriveSeconds = 20
   ReadySeconds = 20
   CountdownSeconds = 3
   ReturnSeconds = 8
   SubPrioritySeconds = 3

   [Queue.2v2]
   Teams = 2
   TeamSize = 2
   Arena = duel2v2
   Lives = 1
   TimeLimitSeconds = 90

   [Queue.escort-2v2]
   Teams = 2
   TeamSize = 2
   Arena = escort
   Mode = escort
   TimeLimitSeconds = 180
   ```

3. **The arenas:**
   - `arenas/duel2v2/arena.conf` with `#include arenas/(default)/arena.conf` and
     `[Team] DesiredTeams = 2`.
   - Copy `examples/lua/escort` into `lua/` (the zone keeps it outside `lua/`, so the
     official Escort feature can install), then in `arenas/escort/arena.conf` uncomment
     `[ Lua ] Modules = escort` and the
     `[ escort ]` route lines, and add `MatchType = escort` under `[ escort ]` and
     `[Team] MaxFrequency = 102`, so the arena holds one match at a time. Escort's setup
     counts toward the queue's time limit, so leave room for it and the round. For its
     beacon and HUD, make the zone with `--offer-feature-packs`, which offers
     `foundation.escort-hud` zone-wide.
4. **The pack:** `prepare-zone.sh --packs ../oss-client/examples` already offers
   `example.matchmaking`, the pack the module serves by default.
5. **Staff:** `?mm` (queues, ratings, cancelling a match, clearing holds) needs a staff
   group, and `conf/staff.conf` gives one only to a name that logged in with its own
   password. Append the line `deploy/test-zone/passwd-hash.sh <name>` prints to
   `conf/passwd.conf`, and give the name `sysop` (or a group with `cmd_mm` and
   `matchmaking_admin`) in `staff.conf`.

Restart the zone. Players type `?next 2v2` in `duel2v2` (or `?next escort-2v2` in
`escort`), then `?ready`. A client with the pack sees the queue, the match card and the
rating changes in its window and hears the sounds; a classic client gets the same as chat
lines.

**What to check:**
- **The match:** found, the ready check, the countdown, play, and the end with the winner.
  Then `?mm rating <name> <group>` shows each player's new mean, uncertainty and placement
  count.
- **A lag-out and a sub:** a player who disconnects has `ReturnSeconds` to come back and
  `?return`. After that their slot is open, anyone in the arena may `?sub` into it, and the
  player who left is held 5 minutes (`?next` says how long is left).
- **A match falling through:** a player who doesn't `?ready` in time cancels the match, the
  others go back to the queue, and that player is held 3 minutes.

Ratings, matches and holds are kept in `data/matchmaking.db`, with its write-ahead log
beside it (`matchmaking.db-wal` and `matchmaking.db-shm`). Stop the zone and move the three
files aside to start them afresh.

## Remove it

Run `systemctl disable --now oss-test-zone-gateway oss-test-zone`, remove the two units, and
remove `/opt/oss-test-zone`. `/var/lib/oss-test-zone` holds the zone's data, and
`/var/www/oss-test-zone` the page. Keep both until you are sure they aren't needed, since
deleting them can't be undone.
