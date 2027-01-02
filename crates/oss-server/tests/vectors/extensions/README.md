# Extension spec vectors

Copied unchanged from `conformance/vectors/` of
[subspace-foundation/subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
at commit `e9bc2191d2f8a6fa4bd30b770e876f5e32404c0b` (spec 0.1.0, draft; that
repository is MIT-licensed). Vendored so the tests run offline and always
check the same cases; `tests/extension.rs` checks the case count.

- `ship-visual/fanout.json` (copied later, at commit
  `9f4c65672d5a7b584fa4cfeaa2cc76cd9455ffa5`, ship-visual 0.1.0): the `fanout`
  operation, which `oss_server::modules::shipvisual::fanout` implements;
  `tests/shipvisual.rs` runs it and checks the case count.
- `pack-format/zone-declaration.json`: the `parse_packs_setting` operation,
  which `oss_server::modules::extension::parse_packs_setting` implements.
- `pack-format/archive.json` and `pack-format/manifest.json`, with the
  archives they name in `fixtures/pack-format/` (copied at commit
  `2ded7835ed49c5eec79eb83e9f730c09bc20c477`, pack-format 0.3.0): the
  `validate_archive` and `validate_manifest` operations, which
  `oss_server::modules::pack_archive::{check_archive, check_manifest}`
  implement; `tests/pack_archive_vectors.rs` runs them and checks the case
  counts.

- `banners/` (copied at commit `b1b4d67d799226f28d135946551f8bc7251d6f56`, banners 0.1.0): `messages`,
  `assemble`, `check` and `frame_at`, which
  `oss_server::modules::banners` implements; `tests/banner_seq.rs` runs every
  case and checks the case counts.
The frame codec's own vectors run in oss-core (`oss-proto`).
- `zone-link/` and `fixtures/zone-link/` (copied at commit
  `db3d6193e4284d7935dae6b82bfd15245d0e46b1`, zone-link 0.2.1):
  `parse_frame`, `normalize_code`, `auth_proof` and `answer`, which
  `oss_server::modules::zonelink::{proto, ops}` implement;
  `tests/zonelink_vectors.rs` runs them and checks the case counts. The
  feature ops (`features.json`, and the `answer.json` cases with a features
  store) run against a real zone and the features store, through
  `zonelink::serve`, in `tests/zonelink_features_vectors.rs`, which also runs
  `zone_facts.json` as a site reads the zone's `zone_info`.
- `zone-link/pack-signature-files.json`, with the `fixtures/zone-link/psf-*`
  bundles and `fixtures/zone-link/look-race-1.2.0.feature.zip` (copied at
  commit `f271960dfefb6ed9e02d8e833a84d96fa860bb48`, zone-link 0.42.2; the
  JSON copied again at commit `8dc078c525790d5f3d42c6753ed4e1e514262803`,
  zone-link 0.47.4, where two cases list features sorted by id): the pack
  signature files feature ops keep beside the pack archives, run in
  `tests/zonelink_features_vectors.rs`.
- `zone-link/answer.json` and `zone-link/arenas.json`, and the
  `fixtures/zone-link/example.owner-*.zip` packs (copied later, at commit
  `0fbc7fdfb886bc908c3c2846fc7f7fb73038bbae`, zone-link 0.4.0): the arena
  ownership ops, `arena_event` and `ready.arena_after`, and catching up
  (`catch_up`), which `oss_server::modules::zonelink::arenas` implements,
  and the owner writes and `arena_content`, `changed` events and
  `ready.arena_changes`, which `oss_server::modules::zonelink::writes`
  implements;
  `tests/zonelink_vectors.rs` runs them, and the arena owners' feature ops
  run in `tests/zonelink_features_vectors.rs`.
- `hill/messages.json` (copied from the spec branch adding hill 0.1.0, draft):
  `decode` and `encode`, which `oss_server::modules::hill::codec` implements;
  `tests/hill.rs` runs them and checks the case count.
- `name-effects/messages.json` (copied from the spec branch adding
  name-effects 0.1.0, draft): `decode` and `encode`, which
  `oss_server::modules::nameeffects::codec` implements; `tests/nameeffects.rs`
  runs them and checks the case count.
- `lua-server-api/api.json`, `game-events.json` and `game-modes.json`
  (copied at commit `d257c9ef748ff1692e3a26f898f134b2a1af270c`,
  lua-server-api 0.3.0): the `run` operation with the `server` profile, which
  `oss_server::lua` implements; `tests/lua_vectors.rs` runs them and checks
  the case counts.
- `lua-server-api/api-0-4.json` and `settings.json` (copied at commit
  `c4d3b049aea543111720f60592854e628aa49319`, lua-server-api 0.4.0): the `run` operation and
  `parse_settings`, which `oss_server::lua::settings::parse_settings`
  implements; `tests/lua_vectors.rs` runs them and checks the case counts.
- `lua-server-api/api-0-7.json` and `settings.json` (copied at commit
  `db3d6193e4284d7935dae6b82bfd15245d0e46b1`, lua-server-api 0.7.0): large
  sends, `items.info` and `ledger.transact`; `tests/lua_vectors.rs` runs them
  and checks the case counts.
- `lua-server-api/matchmaking.json` and `settings.json` (copied at commit
  `7143958077df7130967106e1e2448a970e79bdee`, lua-server-api 0.8.0): `mm.play` and the
  match callbacks and calls, through the `match_*` game steps, and the
  manifest cases with versions above 0.8.0; `tests/lua_vectors.rs` runs them
  and checks the case counts.
- `lua-sandbox/*.json` and `fixtures/lua-sandbox/*.lua` (copied at commit
  `d257c9ef748ff1692e3a26f898f134b2a1af270c`, lua-sandbox 0.2.0): the `run` operation with
  the `common` profile, which every profile must pass; `tests/lua_vectors.rs`
  runs them under the server profile and checks the case counts.
  `lua-sandbox/limits.json` is newer, copied at commit
  `2ded7835ed49c5eec79eb83e9f730c09bc20c477` (lua-sandbox 0.3.0: the
  per-second instruction budget).
- `game-hud/messages.json`, `markers.json` and `npc.json` (copied at commit
  `b22373dc270ec7f128a3b2283432bb62edb45f17`, game-hud 0.3.0): `decode` and `encode`, which
  `oss_server::lua::hud` implements; `tests/gamehud_vectors.rs` runs them
  and checks the case counts.
- `feature-bundle/archive.json`, `manifest.json`, `signature.json`,
  `resolve.json` and `migrate.json`, with the bundles they name in
  `fixtures/feature-bundle/` (copied at commit
  `9575911ad65f5a0408fd8f5ecf9a8d13322b4bda`, feature-bundle 0.2.0):
  `check_feature`, `parse_feature`, `verify_signature`, `resolve` and
  `migrate`, which `oss_server::modules::features::bundle` implements;
  `tests/features_vectors.rs` runs them and checks the case counts.
- `bots/messages.json` (copied at commit
  `a9c189592bee6ef635a95cb6de757cc80625f63c`, bots 0.4.0, draft) and
  `names.json`, `room.json` and `who-plays.json` (copied at commit
  `055606359e618a67384d792eefbc7c41826ae742`, bots 0.2.0, draft, unchanged
  through 0.4.0): `decode`, `encode`, `check_name`, `room` and `who_plays` through
  the oss-proto functions `oss_server::modules::bots` uses, and each
  `who_plays` case again through a zone with real pilots and bots;
  `tests/bots.rs` runs them and checks the case counts. `messages.json` and
  `room.json` were copied again, with `fill.json` new, at bots 0.5.1: see
  that entry below.
- `zone-link/answer.json`, `arenas.json`, `features.json` and
  `owner-features.json`, `fixtures/zone-link/*.feature.zip`, the
  `feature-bundle/` vectors and their fixtures, and
  `lua-server-api/settings.json` (copied later, at commit
  `c2de3a889e641e97aa7982fae8b3eb2c1c9018b3`, zone-link 0.5.0 and feature-bundle 0.4.0;
  `feature-bundle/owner.json` from the later commit `a0d76091045fdec19231ed37a5bf845229f727ca`): the owner
  feature ops, arena-only packs and the `[owner]` table.
  `tests/zonelink_features_vectors.rs` runs the zone-link ones against a
  real zone and `tests/features_vectors.rs` the feature-bundle ones, the
  pack-only bundles' cases (feature-bundle 0.3.0, zone-link 0.2.2) included.
  `settings/run-bad-manifest` (written before lua-server-api 0.9.0,
  which this server implements) is skipped in `tests/lua_vectors.rs`.
- `lua-server-api/staff-levels.json` and `settings.json` (copied later, at
  commit `e09fd8f8aad63ae33fc5c9384152cf020147c71a`, lua-server-api 0.13.0):
  `player.level`, `player.has` and command levels, which
  `tests/lua_vectors.rs` runs with the test host's `groups`, players'
  `group`, `arena_group` and `record`, and `owner_script`. `settings.json`'s
  `api-newer-patch` now names API 0.13.1, newer than this server's 0.9.0
  (it lacks 0.10.0 and 0.11.0), so it is skipped there and checked at
  0.9.1 by `a_newer_patch_of_this_servers_api_is_accepted`.
- `zone-link/arenas.json`, `owner-features.json` and `owner-packs.json`,
  `feature-bundle/owner.json`, and the fixtures they name in
  `fixtures/zone-link/` (copied later, at commit
  `78efd41cb02b70498d31551ec9df50aaf3501f07`, zone-link 0.8.0): owner pack ids, read-op errors without
  `stage` or `rolled_back`, and an open `changed` `what` (0.6.0).
  `tests/zonelink_vectors.rs` runs the `set_arena_pack` cases of
  `owner-packs.json` and `tests/zonelink_features_vectors.rs` its feature
  case.
- `zone-link/bots.json` (copied at commit
  `78efd41cb02b70498d31551ec9df50aaf3501f07`, zone-link 0.6.0 as 0.8.0 has it): the bot ops,
  `list_bots` and `set_bots`, through
  `oss_server::modules::zonelink::botops::answer` and a modelled zone;
  `tests/zonelink_vectors.rs` runs every case and checks the count, and
  `tests/bots.rs` checks the ops against a real zone.
- `zone-link/join.json` (copied at commit
  `e34914ddd0105dba22eeba4d9d371a0dcbfe0953`, zone-link 0.7.0): `join_link`, through
  `oss_server::modules::zonelink::proto::join_link`, and the zone's own
  `[ZoneLink] PlayUrl` check against each case; `tests/zonelink_play_url.rs`
  runs them and checks the case count.
- `feature-bundle/pack-settings.json` and the `fixtures/feature-bundle/pc-*`
  bundles it names, and `pack-format/layouts.json` (copied at commit
  `17bd28988ff47b5940cde65e6f5e425da18d7615`, feature-bundle 0.5.0 and
  pack-format 0.4.0): pack choices and `[[layout]]`, through
  `oss_server::modules::features::bundle` and
  `oss_server::modules::pack_archive::load_layouts`;
  `tests/features_vectors.rs` and `tests/pack_archive_vectors.rs` run them
  and check the case counts. The older feature-bundle files lack
  `pack_settings` and `layouts`, which compare as `{}` and `[]`.
- `zone-link/pack-choices.json` with `fixtures/zone-link/score-race-*.feature.zip`,
  and `pack-settings/zone-keys.json` (copied at commit
  `17bd28988ff47b5940cde65e6f5e425da18d7615`, zone-link 0.9.0 and
  pack-settings 0.2.0): `feature.layout` in the pack's settings store, and
  zone keys. `tests/zonelink_features_vectors.rs` runs the first, reading
  `after.stores` from each case arena's store for the packs of the case's
  bundles; `tests/packsettings_zone_keys.rs` runs the second through
  `oss_server::modules::packsettings::apply_zone_write`. Both check the
  case counts.
- `zone-link/comods.json`, and `answer.json`, `arenas.json` and `bots.json`
  again (copied at commit `2058b1cdd5e662f005fc7e40b3be835be5f337fa`,
  zone-link 0.10.0): arena co-moderators, `add_arena_comod` and
  `remove_arena_comod` in `zone_info`'s `ops`, and `comods_max`.
  `tests/zonelink_vectors.rs` runs the co-moderator cases and
  `tests/zonelink_features_vectors.rs` the feature settings one; both check
  the case counts.
- `zone-link/bots.json` and `zone-link/comods.json` (copied at commit
  `a9c189592bee6ef635a95cb6de757cc80625f63c`, zone-link 0.12.0): bots'
  skill (0.11.0) and senses (0.12.0) in the bot ops. `tests/zonelink_vectors.rs`
  runs every case of both and checks the counts.
- `zone-link/owner-settings.json` (copied at commit
  `d7c6fae949326ee1e8708d0a933a455564216522`, zone-link 0.15.1): owner
  settings for editors (0.14.0): `bool` and `choice` types, the operator's
  label, help and group (`[OwnerSettingText]`), and `set_arena_settings`'
  `dry_run`, which `oss_server::modules::zonelink::writes` implements;
  `tests/zonelink_vectors.rs` runs every case and checks the count.
- `zone-link/arena-controls.json`, and `answer.json`, `arenas.json`,
  `bots.json` and `owner-settings.json` again (copied at commit
  `4a8d1e47dc001f1e04c10617992f9d99d8bb4421`, zone-link 0.16.0): arena
  controls, which `oss_server::modules::zonelink::controls` implements, and
  the control ops and policy members in `zone_info`;
  `tests/zonelink_vectors.rs` runs every case and checks the counts.
- `feature-bundle/owner.json` and `fixtures/feature-bundle/owner-staged.feature.zip`
  and `owner-staged-range.feature.zip` (copied at commit
  `8f32e172a0b9d74fc130ce1503b0ee524b1032db`, feature-bundle 0.6.0): a
  `staged_regions` setting as an owner setting, accepted with limits and
  refused for a `max` above its own; `tests/features_vectors.rs` runs them and
  checks the case count. Zone-link 0.13.0's rectangles in stages have no
  zone-link vectors; `lua::map`'s tests and `tests/lua_escort.rs` cover them.
- `feature-bundle/pack-settings.json` with `fixtures/feature-bundle/pc-map-*.feature.zip`,
  `pack-settings/zone-keys.json`, and `zone-link/pack-choices.json` with
  `fixtures/zone-link/course-race-1.0.0.feature.zip` (copied at commit
  `a997ed743c8ef47da9ad91a82f0db0dd266bc970`, feature-bundle 0.7.1,
  pack-settings 0.3.0 and zone-link 0.16.1): `point` and `path` pack choices,
  through `oss_server::modules::features::{bundle, ops, store}` and
  `oss_server::modules::packsettings::apply_zone_write`, each with its own room
  in the pack's store; `tests/features_vectors.rs`,
  `tests/packsettings_zone_keys.rs` and `tests/zonelink_features_vectors.rs`
  run them and check the case counts.
- `zone-link/one-pack.json` (copied at commit
  `1139eca086de0c4480704a136ca3d4b8347f8280`, zone-link 0.17.0): One pack per
  id, a feature whose pack the zone's own `[Packs]` has at another version
  refused with `pack_conflict`, through `oss_server::modules::features::ops`;
  the harness writes the case's `zone_packs` as global `[Packs]`.
  `tests/zonelink_features_vectors.rs` runs it and checks the case count. The
  page's other rule, no arena-only copy of a pack id the zone offers, has no
  vectors; `tests/extension.rs` covers it.
- `zone-link/adopt.json` (copied at commit
  `13d6bc62e3380c29fee295208f0219487bf639ef`, zone-link 0.20.1), with the op lists of
  `zone-link/answer.json`, `arenas.json`, `bots.json` and
  `owner-settings.json` gaining `adopt_arena` from the same commit (not the
  later `set_arena_npc_pack`, which this zone doesn't have yet): staff
  giving an arena from the zone's configuration an owner, through
  `oss_server::modules::arenaown::answer`. `tests/zonelink_vectors.rs` runs
  it with the arena cases and checks the case count;
  `tests/arenaown_adopt.rs` covers `?arenaowner`.
- `zone-link/limits.json` (copied at commit
  `8f7c81662c7521bdfb76890bf4973212a77042c9`, zone-link 0.21.0), with
  `adopt.json`, `answer.json`, `arenas.json`, `bots.json`, `comods.json` and
  `owner-settings.json` from the same commit (their op lists still without
  `set_arena_npc_pack`, as above): arena limits for players and not staff,
  `create_arena`, a player's own limit with `set_arena_limit` and
  `list_arena_limits`, `list_my_arenas`' `per_player` and `transfer_arena`
  without a limit, through `oss_server::modules::zonelink::arenas`.
  `tests/zonelink_vectors.rs` runs them with the arena cases and checks the
  case count; `tests/arenaown_limits.rs` covers the zone keeping the limits.
- `pack-format/look.json` and `look-values.json` (copied at commit
  `0c630f38175e448d8e20fefa8f0bb2f481c713f6`, pack-format 0.5.0): a pack's
  look, `load_look` and `read_look_value`, which
  `oss_server::modules::look::{load_look, read_value}` implement; they name
  no fixtures. `tests/look_vectors.rs` runs every case, checks the case
  counts, and checks the look's serde form against each `load_look` result.
- `pack-settings/zone-keys.json`, `feature-bundle/look.json` with
  `fixtures/feature-bundle/look-owner-*.feature.zip`, and `zone-link/look.json`
  with `fixtures/zone-link/look-race-*.feature.zip` (copied at the same
  commit, pack-settings 0.4.0, feature-bundle 0.8.0 and zone-link 0.18.0): a
  pack's look as `look.<key>` settings, zone keys with their room, checked
  against `[owner]` and written to the store, through
  `oss_server::modules::{packsettings, features}`.
  `tests/packsettings_zone_keys.rs`, `tests/features_vectors.rs` and
  `tests/zonelink_features_vectors.rs` run them and check the case counts.
  `pack-format/look.json` was copied again at commit
  `a58be707c63b0b74cafbf085733d8df62259e9d8` (pack-format 0.9.0, an `int`
  setting's bounds fit 32 bits).
  `zone-link/look.json` and `look-race-1.1.0.feature.zip` were copied again
  at commit `f65733dafb878c9d5b4fc915c6f2342ac76c6d4d`, whose rebuilt 1.1.0
  bundle narrows `[owner]` to the variants its pack has.
- `zone-link/zone-packs.json` with `fixtures/zone-link/example.zone-hud-*.zip`
  and `example.look-hud-1.0.0.zip` (copied at commit
  `ee62953ccb6bf6d7185447c7421e0e83024e9d23`, zone-link 0.23.0), with
  `answer.json`, `arenas.json`, `bots.json` and `owner-settings.json` from the
  same commit, their op lists gaining `list_zone_packs` and
  `configure_zone_pack` (and still without `set_arena_npc_pack`, which this
  zone doesn't have yet): the zone's own packs, their look values and the
  stores they write, through `oss_server::modules::features::ops`.
  `tests/zonelink_features_vectors.rs` runs them and checks the case count;
  `tests/zonelink_zone_packs.rs` covers the stores at start, a new arena, a
  pack off the list and a rollback.
  `zone-packs.json` itself was copied again at commit
  `5217c73194414a5831e39fa85587e243ce4e6ad7`, zone-link 0.23.2: its two
  failure cases (0.23.1) set `write_fails`, which the runner models through
  the features store's `WriteCheckSource`, and `zone-packs-preview-bad` no
  longer expects `stage` and `rolled_back` on a preview's error (0.23.2).
- `zone-link/zone-arenas.json` and `arena-controls.json` (copied unchanged
  at commit `361b3db8658b9e3019187c55a6180b77b36e66e8`, zone-link 0.25.0),
  with the changed cases of `answer.json` (`list-arenas-owner` and
  `list-arenas-sysop`, gaining `list_arenas`' `record`) and of
  `arenas-owner-may.json` (`ow-content-no-record`, now `forbidden`) from
  the same commit put in place in `answer.json` and `arenas.json`; the rest
  of those two files is as before (still the older, unsplit `arenas.json`,
  and op lists without `set_arena_npc_pack`). Staff using the owner
  writes, `arena_content`, the control ops and the owner feature ops on a
  zone arena, an arena that exists with no record, through
  `oss_server::modules::zonelink::{writes, controls}`.
  `tests/zonelink_vectors.rs` runs the owner writes, `arena_content` and
  control-op cases and `tests/zonelink_features_vectors.rs` the two owner
  feature op cases, each checking its case count; `tests/zone_arenas.rs`
  covers public arena `0` and a configured arena in a real zone, and the
  zone's audit log of zone-arena ops.
- `zone-link/chat-token.json` (copied at commit `26fb9bb5d74fe5a08d30068edaa5cf8688850504`, zone-link
  0.26.0): `chat_token` and `check_chat_token`, which
  `oss_server::modules::zonelink::chat_token::{make, check}` implement;
  `tests/chat_token_vectors.rs` runs every case and checks the case count.
- `zone-link/staff-levels.json` (copied at commit `717d0ca979e1033f5afe1c299546279508869ac0`, zone-link
  0.28.1, whose staff-list entries count by the arena's base name), with
  the changed case `arena-group-overrides` of `answer.json` from commit
  `072e2d6974d6c0cc7bc279051384d4787deacf5e` (zone-link 0.28.0) put in place
  (an arena group now adds to the global group); the rest of `answer.json` and the other files are as before, so
  their `zone_info` cases predate `my_rights` and the runners compare
  `zone_info`'s `ops` with `my_rights` left out (and, since owner scripts,
  the seven script ops and `arenas`' `owner_scripts` and
  `script_store_max_bytes`). Staff levels and scopes,
  `oss_server::modules::zonelink::rights`: `tests/zonelink_staff_levels.rs`
  runs every `rights` and `may` case, `tests/zonelink_vectors.rs` the
  `answer` cases, and `tests/zonelink_features_vectors.rs` the one
  with a features store, each checking its case count.
- `zone-link/owner-scripts.json` (copied at commit
  `606d65fe06ec8031e23eb1dc1775208b5c13ac9c`, zone-link 0.31.1): the owner
  script ops of zone-link 0.27.0, which
  `oss_server::modules::zonelink::{scripts, writes}` implement.
  `tests/zonelink_vectors.rs` runs the script ops' `answer` cases and
  `transfer_arena`'s, checking their count, and `zone_info`'s script policy;
  `OwnerSettings` `all`'s `set_arena_settings` and `arena_content` cases
  (all but one, as the test says),
  and `get_settings`'; the `owner_script` cases, which run scripts, wait
  for that part. `tests/zonelink_features_vectors.rs` runs the two feature
  cases, whose op clears a module's section first, with the archive of
  `fixtures/zone-link/beacon-skin-1.2.0.feature.zip` copied from the same
  commit.
- `zone-link/owner-settings-keys.json` (copied at commit
  `efbe2e0b6034a6a67b2e1d9129ba67dded122ad5`, as zone-link 0.31.0 wrote it):
  owner settings over several keys, `OwnerSettings` then `OwnerSettings2`
  to `OwnerSettings16`, which
  `oss_server::modules::zonelink::writes::owner_settings_entries` reads.
  `tests/zonelink_vectors.rs` runs every case and checks the case count;
  the other files stay at the commits above.
- `zone-link/my-rights-staff.json` (copied at commit
  `efbe2e0b6034a6a67b2e1d9129ba67dded122ad5`, zone-link 0.34.0): each
  `my_rights` entry's staff list line on its own, in `staff`, which
  `oss_server::modules::zonelink::rights::rights` gives.
  `tests/zonelink_staff_levels.rs` runs its `rights` and `may` cases and
  `tests/zonelink_vectors.rs` its `answer` case, each checking the case
  count. The `rights` results and `my_rights` answers of
  `staff-levels.json`, written before 0.34.0, are compared without
  `staff`, as the spec says.
- `feature-bundle/npc.json` and the `fixtures/feature-bundle/npc-*`
  bundles it names (copied at commit
  `34e659d50bcfb38920e587d90e5aaa96fa074fa3`, feature-bundle 0.11.0): NPC
  packs (`kind = "npcs"`) and mode bundles' `arena/` folders, checked
  through `oss_server::modules::features::bundle`;
  `tests/features_vectors.rs` (`npc_vectors`) runs every case and checks
  the case count.
- `zone-link/dry-run.json` (copied at commit
  `efbe2e0b6034a6a67b2e1d9129ba67dded122ad5`, as zone-link 0.30.3 wrote
  it): the feature settings dry run of `set_arena_feature_settings`
  (zone-link 0.30.0). `tests/zonelink_features_vectors.rs` runs every case
  and checks the case count, comparing `after.content` without `npc_pack`,
  a part of the page this server's `arena_content` does not build yet; an
  owner feature entry without `graphics` and `graphics_name` compares as
  one with `{}` and `null`, as the spec says.
- `lua-server-api/grants-failed.json` (copied at commit
  `af53cda607dfeb7b83301e8d04990ad604247f69`, lua-server-api 0.15.0):
  `grants.give` and `grants.take` when the grant store cannot write,
  answering `nil, "failed"`. `tests/lua_vectors.rs` runs every case with
  the test host's `grants.write_fails`, which keeps the grant table in a
  database that has none, so every write fails.
- `zone-link/zone-arenas-audit.json` (copied at commit
  `cd6c2d54065b45a2d692433c7cfe2f965a81b7b2`, zone-link 0.41.0): the zone
  arenas' audit log, a staff write recorded done or refused and no dry
  run recorded. `tests/zonelink_vectors.rs` (`zone_arena_audit_vectors`)
  runs every case and checks the count, comparing all of `after` but
  `zone_audit` and `after.content`'s `npc_pack` (a part of the page this
  server's `arena_content` does not build yet); `tests/zone_arenas.rs`
  runs each request on a live zone with the case's policy and checks the
  `res` and the zone's audit log against `after.zone_audit`.
- `zone-link/arena-timers.json` and `zone-link/arena-timers-blank.json`
  (copied at commit `ed6165e6d720517918da45914c1c431f26602258`, zone-link
  0.42.3): owner timers (zone-link 0.32.0) and the white-space rule for
  their text (0.36.0), which `oss_server::modules::zonelink::{timers,
  writes}` implement. `tests/zonelink_vectors.rs` (`arena_timer_vectors`)
  runs every case of both and checks the counts, leaving out of
  `zone_info`'s `ops` the 0.41.0 zone pack ops this server does not offer
  yet, and `zone_info_reports_the_timer_policy` checks `timers_max`,
  `owner_writes` and where the timer ops stand. The older files'
  `zone_info` cases are compared without the timer ops and `timers_max`.
  `tests/arena_timers.rs` runs timers on a live zone.
- `zone-link/owner-features.json` (copied again, at commit
  `5861ac954ce8b08d509ff632ce48442c10866937`, zone-link 0.44.0, the file
  itself still at 0.5.0): `install-arenas-limit` names its owner arenas
  `fieldaa` to `fieldck` rather than `field1` to `field63`, which 0.44.0's
  "Numbered arenas" refuses; it answers as before.
  `tests/zonelink_features_vectors.rs` runs it as before. The two 0.44.0
  cases of `zone-arenas.json` (`za-feature-numbered`,
  `za-feature-public-other`) are not copied, since that file is vendored at
  0.25.0; `tests/zone_arenas_features.rs` checks both on a live zone.
- `zone-link/trusted-login.json` (copied at commit
  `1e818f87529bc550305ff564e6e3b1075ba05afd`, zone-link 0.38.0): token
  logins through a biller, the trusted-login marker, which
  `oss_server::modules::billing_ssc::trusted_login` implements;
  `tests/trusted_login_vectors.rs` runs every case (oss-server#473).
- `lua-server-api/npc.json` (copied again at commit
  `2cdd6eece1024ab245f1a47ed4fc309f76b97ec0`, lua-server-api 0.17.1; first
  copied at `2f85243282cb58abb22015a2f96dd67482234ec4`, 0.10.0): the NPC
  script API, `npc.*` and `rpg.*`, now with groups, spawners and the handle
  actions. `tests/lua_vectors.rs` (`server_npc_vectors`) runs the cases this
  server implements and checks the count; the rest are listed in
  `NPC_LATER` with the issue for each (oss-server#550, oss-server#561).
- `feature-bundle/graphics.json` (copied at
  commit `9e9082e54e5ef923889b1afb87f51dfe873d0dad`, feature-bundle 0.12.1
  vectors for the 0.12.0 rules): graphics slots, stock pictures and their
  header checks, through `oss_server::modules::features::bundle`;
  `tests/features_vectors.rs` (`graphics_vectors`) runs every case but two
  that wait on subspace-extensions#446, and checks the count
  (oss-server#578).
- `bots/messages.json`, `room.json` and `fill.json` (copied again, `fill.json`
  new, at commit `66c014bfde262ecdf88cf499581a5a8d9686602a`, bots 0.5.1):
  `messages.json` and `fill.json` at 0.5.0, `room.json` at 0.5.1, which adds
  fill bots to the room; `names.json` and `who-plays.json` are unchanged.
  `tests/bots.rs` runs `fill` through `oss_proto::ext::bots::fill` and the
  fill cases that start with no fill bot through a real zone, and checks
  every file's case count (oss-server#519).
- The zone-link 0.43.0 cases of `zone-link/answer.json`,
  `arena-controls.json` and `staff-levels.json`, from commit
  `54a80df` (subspace-extensions#454): the six new `answer.json` cases
  for a player whose only right is `zonelink_arenas` (zone-wide, and in
  one arena's group, which counts for nothing), put in after `files`;
  `arena-controls.json`'s `list-staff`, now expecting `may_edit` true; and
  `staff-levels.json`'s six read cases for a group with `zonelink_arenas`
  alone, now allowed. Only those cases were put in place: the rest of each
  file is as before, and so is its `spec_version`. `tests/zonelink_vectors.rs`
  runs the first two files (checking `answer.json`'s case count) and
  `tests/zonelink_staff_levels.rs` the third.
- `zone-link/graphics.json`, with `fixtures/zone-link/gfx-*.feature.zip`
  (copied at commit `2cdd6eece1024ab245f1a47ed4fc309f76b97ec0`, zone-link
  0.47.1): Feature graphics (zone-link 0.29.0 to 0.47.1),
  `set_arena_feature_graphics`, the graphics files the zone builds and
  lists, and what the other feature ops refuse for them.
  `tests/zonelink_features_vectors.rs` (`graphics_vectors`) runs the 50
  cases against a features store and checks the count, with three slips in
  the file put right as the spec has it (subspace-extensions#472): the
  staff feature op cases run with the `features` scope, `after.features`
  is sorted by id, and `gfx-update`'s result has `migrated`. A case's
  `after.level_files` is compared as what a player who enters the running
  arena then is sent.
  `tests/zonelink_vectors.rs` (`arena_vectors`) runs the two owner file
  writes. Every `zone_info` case from before 0.29.0 is compared without
  `set_arena_feature_graphics` in `ops`; `tests/zonelink_features_link.rs`
  checks that the zone lists it (oss-server#614).
- `zone-link/zone-packs-owner.json` (copied at commit
  `dedefb9f8d39b4f14e7e3639aa900c9ae263302c`, zone-link 0.44.0): Zone packs
  for owners, `arena_zone_packs` and `set_arena_zone_pack` (zone-link
  0.41.0), and since 0.44.0 none in a numbered arena. Its packs are the
  `fixtures/zone-link/example.*.zip` ones already here.
  `tests/zonelink_features_vectors.rs` (`zone_packs_owner_vectors`) runs the
  30 cases and checks the count. The file keeps one pack store per arena
  name; this server keeps one per folder, so an expected store for an arena
  whose name ends in digits is compared as its base name's. Every
  `zone_info` case from before 0.41.0 is compared without the two ops in
  `ops`; `tests/zonelink_vectors.rs` (`zone_info_offers_the_zone_pack_ops_and_look`)
  checks where the zone lists them, and `look` in `owner_writes`.
- `zone-link/arena-discard.json` (copied at commit
  `cd6c2d54065b45a2d692433c7cfe2f965a81b7b2`, zone-link 0.40.0): an arena's
  owner discarding their own arena where `OwnerControls` has `discard`,
  `archive_arena`'s `move_players`, and the rate of an owner's discard and
  revive, which `oss_server::modules::zonelink::{arenas, controls}`
  implement. `tests/zonelink_vectors.rs` (`arena_discard_vectors`) runs
  every case and checks the count.
