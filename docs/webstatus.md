# webstatus: the zone's state for its own website

`webstatus` lets a zone's web page show the arenas, who is in them and what is said in public,
without speaking the game protocol. It is read-only JSON over HTTP, and it is off unless you turn
it on. With `ChatBridge` on, the page can also talk, through the zone's own chat protocol (see
[Talking from the page](#talking-from-the-page)).

## Turning it on

Both of these:

```ini
; conf/modules.conf
webstatus
```

```ini
; conf/global.conf
[ WebStatus ]
Listen = 127.0.0.1:5480
; ChatLines = 50
```

`Listen` must be a loopback address; any other is refused and logged, and webstatus stays off.
Put a web server in front of it and let that decide what is public. The test-zone kit does this
with Caddy (`deploy/test-zone/Caddyfile`), and its `prepare-zone.sh` turns webstatus on:

```
handle_path /play/api/* {
	reverse_proxy 127.0.0.1:5480
}
```

`ChatLines` is how many public chat lines each arena keeps (default 50, at most 500; 0 keeps
none). They are kept in memory only.

## Endpoints

All `GET`, all JSON, all `Cache-Control: no-store`. Apart from `/chat/ws` (below), nothing else is
routed.

| Request | Answer |
|---|---|
| `/arenas` | `[{"name": "0", "players": 3}, ...]`: every arena except private ones (names starting with `#`), by name. Public arenas are numbers; `"0"` is the main one. |
| `/players?arena=<name>` | `[{"name": "...", "ship": 8, "freq": 0}, ...]`: the players in that arena, by name. `ship` is 0-7, or 8 when spectating. A private or unknown arena gives `[]`. |
| `/chat?arena=<name>&after=<id>` | `{"lines": [{"id": 1733..., "kind": "pub", "name": "...", "text": "...", "at": 1733...}], "next": <id>}`: the arena's kept lines with an `id` above `after` (all of them when `after` is 0 or left out), oldest first. Pass `next` as `after` next time. |

An empty or missing `arena` means `"0"`. In a chat line, `id` is a number that only grows, also
across a restart of the zone. `at` is milliseconds since 1970. `kind` is `"pub"`; a reader should
treat a missing or unknown `kind` as public chat.

## What it never shows

- **Private arenas** (`#name`): no counts, no players and no chat.
- **Chat other than public arena chat**: only public messages and public macros are kept. Team,
  private, remote, channel and staff messages never are, and neither are commands. With the
  `obscene` module loaded, lines are filtered as they are for a player who has the filter on.
- **No player ids, squads, addresses or client types.** Only names, ships and frequencies.

## Talking from the page

With `[WebStatus] ChatBridge = 1` (and the `chatnet` module loaded), `GET /chat/ws` is a
WebSocket that carries the zone's chat protocol (ASSS's ChatNet), one line per text message,
to the zone's chat port and back:

```
→ LOGIN:1;my-page:<name>:<password>     ← LOGINOK:<name>   (or LOGINBAD:<reason>)
→ GO:                                    ← INARENA:0:<freq>, PLAYER:..., ENTERING:..., LEAVING:...
→ SEND:PUB:hello                         ← MSG:PUB:<name>:<text>, MSG:ARENA:<text>, ...
```

The page is an ordinary chat client: it logs in through the zone's own login check, so a page
login is the same name and password as in the game. It sits in the arena as a spectator, and the
zone's flood control and bans apply. The zone records the browser's address before the login
(the last entry of the last `X-Forwarded-For` header, which the web server in front sets), so an
IP ban holds on the web too. Caddy's `reverse_proxy` sets that header to the address it was
connected from. If a CDN or another proxy sits in front of Caddy, that address is the proxy's, and
every chatter shares it (and its limits) unless Caddy is told to trust the proxy: set
[`trusted_proxies`](https://caddyserver.com/docs/caddyfile/options#trusted-proxies) to the proxy's
ranges, and Caddy then passes the browser's address on. A header that can't be read is logged once,
and the peer's address is used instead.

Against password guessing and held slots:
- a socket is closed after 3 refused logins (`LOGINBAD`);
- a socket that has not logged in within `ChatLoginSeconds` is sent `LOGINBAD:Not logged in in
  time.` and closed;
- one address may hold at most `ChatClientsPerIp` sockets.

A message containing a line break closes the connection, and a frame or message longer than the
chat protocol's longest line is refused before it is read.

| Setting | |
|---|---|
| `ChatBridge` | 1 turns `/chat/ws` on (default 0: it answers 404). |
| `Origins` | The page origins that may connect, separated by spaces or commas, e.g. `https://zone.example.org`. Unset: only an `https://` page on the same host as the request (`Origin` matches `Host`); plain `http://` only for `localhost`. Others get 403. |
| `ChatClients` | Connections open at once, default 20 (1 to 1000). Past it, 503. |
| `ChatClientsPerIp` | Of those, from one address, default 3 (1 to 100). Past it, 429. |
| `ChatLoginSeconds` | How long a connection may stay open without logging in, default 10 (1 to 120). |
