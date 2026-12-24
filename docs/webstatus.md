# webstatus: the zone's state for its own website

`webstatus` lets a zone's web page show the arenas, who is in them and what is said in public,
without speaking the game protocol. It is read-only JSON over HTTP, and it is off unless you turn
it on. With `ChatBridge` on, the page can also talk, through the zone's own chat protocol (see
[Talking from the page](#talking-from-the-page)), and with `[ZoneLink] ChatTokens` a page on the
zone's linked site can log in as a site account's bound name (see
[Logging in from a site account](#logging-in-from-a-site-account)).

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

## Logging in from a site account

A page on the zone's linked site (see [zone-link](zone-link.md)) has a site account, not the zone
password of the account's player name, and it must never ask for it. With chat tokens on, the site
gives the signed-in account a short-lived **chat token** for the name it is bound to, and the page
sends the token where the password goes:

```
→ LOGIN:1;my-page:<name>:zlc1.<binding>.<expires>.<nonce>.<mac>
```

The token's form and checks are in the zone-link spec (0.26.0, "Chat tokens"): an HMAC-SHA256 with
the link's secret over the binding, the name (case ignored), the expiry and a nonce. It is good for
one login, within 60 seconds of the zone's own clock.

```ini
; conf/global.conf
[ ZoneLink ]
ChatTokens = 1   ; default 0: off
```

It needs the `zonelink` module and a linked zone. With `ChatTokens` off, the bridge doesn't look
for tokens, and a token is only a password, which is wrong. With it on, a bridge login whose
password starts with `zlc1.` is read as a token and checked only as one; any other is a
password.

It is an ordinary login:
- **The right token logs in** as the bound name and, like any second login, replaces a connection
  already logged in under that name.
- **A wrong token is a wrong password**: `LOGINBAD:incorrect password`, and nothing else happens.
  It counts towards the 3 refused logins that close the socket. Wrong includes tampered, made with
  another secret, for a name its binding doesn't name, expired, more than 60 seconds ahead, and
  already used. The zone logs which check failed, never the token.
- **Every other login check applies.** A `lock`ed name in `passwd.conf` stays locked, bans of the
  name or the address hold, a bot's name stays the bot's, and the bridge's own limits apply.
- **No staff rights.** A token login isn't a verified password, so the name gets the default group,
  not its staff group. The site holds the link's secret, and a site that was broken into must not
  be able to act as staff.
- **Only for listed names.** A binding needs a verified password, so its name is in `passwd.conf`
  `[Users]`. A token for an unlisted name is refused, and it is never registered by
  `RegisterUnknown`. With a biller as the zone's authenticator, see below.
- **Through a biller, only as a trusted login.** A biller knows nothing of tokens. With
  `[Billing] TrustedLogins = 1` (default 0: off), a token login goes to the biller as a **trusted
  login** (zone-link 0.38.0, "Token logins through a biller"): the user login with `make_new` 0,
  an all-zero password and the marker `54 5a` in the 2 bytes after the timezone. A biller that
  trusts the zone lets it in without a password; its bans still apply and it makes no account. The
  player still gets no staff group, and nothing is put in the zone's password cache; while the
  biller is down the cache is not asked. Turn it on only for a biller that honours the marker from
  this zone: any other sees an empty password. `oss-biller` honours it from the zones its operator
  names trusted (`BillerConfig::trusted_zones` by per-zone password, or `--trusted-logins` for the
  one zone that holds its `--password-file` password); none by default. It never trusts a zone that
  connected with an empty password, nor one while another connected zone holds the same password
  or key, and `--trusted-logins` refuses to start without a password that is not empty.

  A trusted login reads and chats; it never changes the account. For the rest of its session the
  zone sends the biller only `?find`, `?squad`, `?squadlist` and a bare `?chat` (matched without
  regard to case), and none of its banner or demographics. `?password=`, the squad commands that
  change a squad and `?chat=` are refused with a message ("A token login cannot change the account:
  log in with your password for that."). `oss-biller` refuses them too, for a zone that would send
  them, and keeps no banner or demographics from such a session.

  With `TrustedLogins` off, tokens don't log in through a biller: the bridge answers them as a
  wrong password itself. A password that is a token (`zlc1.`) typed into a game client is also a
  wrong password there, and so is one shaped like a ticket (`zlt.`) that is not a live ticket for
  that name. None of them ever reaches the biller as a password.
- **No replays after a restart.** Used tokens are remembered in memory. A token that expires
  within 60 seconds of the zone's start is refused, because one used before the restart could still
  be in date. In practice token logins work again about a minute after a start; a page should try
  again.

Inside, the bridge checks the token on the zone and logs in to the chat port with a one-time
ticket (`zlt.` and 24 hex digits, good for 30 seconds, for that name only). `auth_file` takes the
ticket in place of the password check; `billing_ssc`, with trusted logins on, takes it and sends
the trusted login. The token itself is too long for a login's 31-byte
password field.
