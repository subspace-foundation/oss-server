//! Built-in modules and the default module set.
//!
//! Each module is registered under its own name and its ASSS name(s), so an
//! ASSS `conf/modules.conf` loads the equivalent modules unchanged.

pub mod abilities;
pub mod anticheat;
pub mod ap_multipub;
pub mod arenaman;
pub mod arenaown;
pub mod arenaperm;
pub mod assistant;
pub mod auth_file;
pub mod autoturret;
pub mod autowarp;
pub mod balls;
pub mod banners;
pub mod bans;
pub mod billing_ssc;
pub mod bots;
pub mod bricks;
pub mod brickwriter;
pub mod buy;
pub mod capman;
pub mod cfghelp;
pub mod chat;
pub mod chatnet;
pub mod clientset;
pub mod cmdlist;
pub mod cmdman;
pub mod core;
pub mod directory;
pub mod extension;
pub mod fake;
pub mod features;
pub mod fg_turf;
pub mod fg_wz;
pub mod filetrans;
pub mod flagcore;
pub mod fm_lockspec;
pub mod freqowners;
pub mod game;
pub mod game_timer;
pub mod grants;
pub mod hill;
pub mod idle;
pub mod items;
pub mod jackpot;
pub mod koth;
pub mod lagdata;
pub mod level_swap;
pub mod look;
pub mod mapdata;
pub mod mapnewsdl;
pub mod matchmaking;
pub mod nameeffects;
pub mod notify;
pub mod npc;
pub mod objects;
pub mod obscene;
pub mod pack_archive;
pub mod packrewards;
pub mod packsettings;
pub mod periodic;
pub mod persist;
pub mod playercmd;
pub mod points_goal;
pub mod quickfix;
pub mod record;
pub mod redirect;
pub mod rewards;
pub mod security;
pub mod shipvisual;
pub mod skins;
pub mod staffcmd;
pub mod stafflevels;
pub mod stats;
pub mod titles;
pub mod turf_reward;
pub mod turf_stats;
pub mod voice;
pub mod watchdamage;
pub mod webstatus;
pub mod zonelink;

use crate::module::ModuleCatalog;
use crate::net::Transport;
use crate::zone::Zone;

/// Modules loaded when the zone has no `conf/modules.conf` and the builder
/// was given no list.
pub const DEFAULT_MODULES: &[&str] = &[
    "core",
    "arenaman",
    "capman",
    "clientset",
    "cmdman",
    "chat",
    "obscene",
    "game",
    "mapdata",
    "mapnewsdl",
    "persist",
    "stats",
    "basicstats",
    "auth_file",
    "auth_ban",
    "security",
    "points_kill",
    "flagcore",
    "balls",
    "bricks",
    "banners",
    "koth",
    "objects",
    "freqowners",
    "redirect",
    "lagdata",
    "lagaction",
    "periodic",
    "points_periodic",
    "points_goal",
    "fg_wz",
    "fg_turf",
    "fm_lockspec",
    "turf_reward",
    "points_turf_reward",
    "buy",
    "game_timer",
    "filetrans",
    "sendfile",
    "jackpot",
    "points_flag",
    "notify",
    "playercmd",
    "staffcmd",
    "admin",
    "anticheat",
];

/// Every module shipped with this crate, under its own name and its ASSS name.
pub fn builtin_catalog() -> ModuleCatalog {
    let mut c = ModuleCatalog::default();
    // "core" is also in module::BUILT_INTO_CORE; registering it here makes
    // the lifecycle module load when modules.conf lists it.
    c.register("core", &[], || core::CoreModule);
    c.register("admin", &[], || crate::admin::AdminModule);
    c.register("webstatus", &[], || webstatus::WebStatusModule);
    c.register("zonelink", &[], || zonelink::ZoneLinkModule);
    c.register("arenaman", &[], || arenaman::ArenaManModule);
    c.register("capman", &[], || capman::CapManModule);
    c.register("clientset", &[], || clientset::ClientSetModule);
    c.register("cmdman", &[], || cmdman::CmdManModule);
    c.register("chat", &[], || chat::ChatModule);
    c.register("chatnet", &[], || chatnet::ChatNetModule);
    c.register("anticheat", &[], || anticheat::AntiCheatModule);
    c.register("directory", &[], || directory::DirectoryModule);
    c.register("obscene", &[], || obscene::ObsceneModule);
    c.register("game", &[], || game::GameModule);
    c.register("mapdata", &[], || mapdata::MapDataModule);
    c.register("mapnewsdl", &[], || mapnewsdl::MapNewsDlModule);
    c.register("stats", &["scoring:stats"], || stats::StatsModule);
    c.register("basicstats", &["scoring:basicstats"], || {
        stats::BasicStatsModule
    });
    c.register("points_kill", &["scoring:points_kill"], || {
        stats::PointsKillModule
    });
    c.register("security", &["security:security"], || {
        security::SecurityModule
    });
    c.register("flagcore", &[], || flagcore::FlagCoreModule);
    c.register("balls", &[], || balls::BallsModule);
    c.register("bricks", &[], || bricks::BricksModule);
    c.register("brickwriter", &["funky:brickwriter"], || {
        brickwriter::BrickWriterModule
    });
    c.register("banners", &[], || banners::BannersModule);
    c.register("billing_ssc", &[], || billing_ssc::BillingSscModule);
    c.register("koth", &[], || koth::KothModule);
    c.register("objects", &[], || objects::ObjectsModule);
    c.register("freqowners", &[], || freqowners::FreqOwnersModule);
    c.register("redirect", &[], || redirect::RedirectModule);
    c.register("lagdata", &[], || lagdata::LagDataModule);
    c.register("lagaction", &[], || lagdata::LagActionModule);
    c.register("persist", &["scoring:persist"], || persist::PersistModule);
    c.register("periodic", &["scoring:periodic"], || {
        periodic::PeriodicModule
    });
    c.register("points_periodic", &["scoring:points_periodic"], || {
        periodic::PointsPeriodicModule
    });
    c.register("points_goal", &["scoring:points_goal"], || {
        points_goal::PointsGoalModule
    });
    c.register("fg_wz", &["<py> fg_wz"], || fg_wz::FgWzModule);
    c.register("fm_lockspec", &[], || fm_lockspec::FmLockSpecModule);
    c.register("buy", &[], || buy::BuyModule);
    c.register("game_timer", &[], || game_timer::GameTimerModule);
    c.register("watchdamage", &[], || watchdamage::WatchDamageModule);
    c.register("ap_multipub", &[], || ap_multipub::ApMultiPubModule);
    c.register("autowarp", &["funky:autowarp"], || autowarp::AutoWarpModule);
    c.register("turf_stats", &["turf:turf_stats"], || {
        turf_stats::TurfStatsModule
    });
    c.register("turf_reward", &["turf:turf_reward"], || {
        turf_reward::TurfRewardModule
    });
    c.register("points_turf_reward", &["turf:points_turf_reward"], || {
        turf_reward::PointsTurfRewardModule
    });
    c.register("filetrans", &[], || filetrans::FileTransModule);
    c.register("sendfile", &[], || filetrans::SendFileModule);
    c.register("arenaperm", &[], || arenaperm::ArenaPermModule);
    c.register("arenaown", &[], || arenaown::ArenaOwnModule);
    c.register("cfghelp", &[], || cfghelp::CfgHelpModule);
    c.register("quickfix", &[], || quickfix::QuickfixModule);
    c.register("extension", &[], || extension::ExtensionModule);
    c.register("fake", &[], || fake::FakeModule);
    c.register("assistant", &[], || assistant::bot::AssistantModule);
    c.register("npc", &[], || npc::NpcModule);
    c.register("rpg", &[], || npc::rpg::RpgModule);
    c.register("autoturret", &["funky:autoturret"], || {
        autoturret::AutoTurretModule
    });
    c.register("record", &["funky:record"], || record::Record);
    c.register("idle", &[], || idle::IdleModule);
    c.register("features", &[], || features::FeaturesModule);
    c.register("cmdlist", &[], || cmdlist::CmdListModule);
    c.register("shipvisual", &[], || shipvisual::ShipVisualModule);
    c.register("grants", &[], || grants::GrantsModule);
    c.register("titles", &[], || titles::TitlesModule);
    c.register("skins", &[], || skins::SkinsModule);
    c.register("nameeffects", &[], || nameeffects::NameEffectsModule);
    c.register("lua", &[], || crate::lua::host::LuaModule);
    c.register("voice", &[], || voice::VoiceModule);
    c.register("hill", &[], || hill::HillModule);
    c.register("bots", &[], || bots::BotsModule);
    c.register("matchmaking", &[], || matchmaking::MatchmakingModule);
    c.register("packsettings", &[], || packsettings::PackSettingsModule);
    c.register("items", &[], || items::ItemsModule);
    c.register("rewards", &[], || rewards::RewardsModule);
    c.register("fg_turf", &["<py> fg_turf"], || fg_turf::FgTurfModule);
    c.register("jackpot", &["scoring:jackpot"], || jackpot::JackpotModule);
    c.register("points_flag", &["scoring:points_flag"], || {
        jackpot::PointsFlagModule
    });
    c.register("auth_file", &[], || auth_file::AuthFileModule);
    c.register("auth_ban", &["bans"], || bans::BansModule);
    c.register("notify", &[], || notify::NotifyModule);
    c.register("playercmd", &[], || playercmd::PlayerCmdModule);
    c.register("staffcmd", &["admincmd"], || staffcmd::StaffCmdModule);
    c
}

/// The transport used when the builder isn't given one.
pub fn default_transport(zone: &mut Zone) -> Box<dyn Transport> {
    Box::new(crate::transport::SubspaceTransport::new(zone))
}

/// Accepts no connections.
pub struct NullTransport;

impl Transport for NullTransport {
    fn on_datagram(
        &mut self,
        _: &mut Zone,
        _: &dyn crate::net::DatagramIo,
        _: usize,
        from: std::net::SocketAddr,
        data: &[u8],
    ) {
        tracing::debug!(target: "net", %from, len = data.len(), "no transport; dropping datagram");
    }

    fn flush(&mut self, zone: &mut Zone, _: &dyn crate::net::DatagramIo) {
        let out = zone.take_outbox();
        zone.return_outbox(out);
    }

    fn tick(&mut self, _: &mut Zone, _: &dyn crate::net::DatagramIo) {}
}
