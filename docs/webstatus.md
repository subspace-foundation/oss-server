# webstatus: the zone's state for its own website

`webstatus` lets a zone's web page show the arenas, who is in them and what is said in public,
without speaking the game protocol. It is read-only JSON over HTTP, and it is off unless you turn
it on.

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

All `GET`, all JSON, all `Cache-Control: no-store`. Nothing else is routed.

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
