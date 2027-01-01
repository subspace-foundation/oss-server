//! One server module running: its current script version, its events and
//! requests, timers and reloads, as the `lua-server-api` page defines them.
//! Nothing here touches the zone, so the conformance vectors run it as it is.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use oss_sandbox::mlua::MultiValue;
use oss_sandbox::{ErrorClass, Failure, Limits, Outcome, Script, Value};

use super::api::{self, Out, ServerApi, Shared};
use super::settings::{self, Manifest, SettingsError};

/// The wall-clock backstop for a module's main chunk, when it is loaded or
/// reloaded, in place of the 50 ms a call has
/// (oss-server#553). A load does one-off setup a handler doesn't, and the
/// zone loads a module whenever an arena starts it, busy or not: a light
/// main chunk in a debug build on a starved CPU passed 50 ms and left the
/// module disabled. The instruction budget still bounds a load's work.
pub const LOAD_TIME: std::time::Duration = std::time::Duration::from_secs(1);

/// The limits a zone runs a module under: the sandbox's defaults, with
/// [`LOAD_TIME`] for its loads.
pub fn zone_limits() -> Limits {
    Limits {
        load_time: Some(LOAD_TIME),
        ..Limits::default()
    }
}

thread_local! {
    static HELD_CALLS: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Holds the call backstop of every module this thread loads from now on
/// to `call_time`, whatever limits the load is given, until `None` is set
/// again. Returns the value it replaces.
///
/// Public for the tests only (oss-server#600): with a call time no call
/// stays under, a load in a test shows which backstop a zone path holds it
/// to, [`LOAD_TIME`] or the call's, without depending on how fast the
/// machine is. No zone sets it.
#[doc(hidden)]
pub fn hold_calls_to(call_time: Option<std::time::Duration>) -> Option<std::time::Duration> {
    HELD_CALLS.with(|h| h.replace(call_time))
}

/// `limits`, with the call backstop [`hold_calls_to`] holds, if any.
fn held(mut limits: Limits) -> Limits {
    if let Some(t) = HELD_CALLS.with(std::cell::Cell::get) {
        limits.call_time = Some(t);
    }
    limits
}

/// What one step did: the values or failure, and the effects in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// Return values, or how the call failed.
    pub result: Result<Vec<Value>, Failure>,
    /// What the module asked for, in order.
    pub effects: Vec<Out>,
}

impl Step {
    pub(super) fn values(values: Vec<Value>, effects: Vec<Out>) -> Self {
        Self {
            result: Ok(values),
            effects,
        }
    }
}

/// A running module.
pub struct Engine {
    pub(super) script: Script<ServerApi>,
    pub(super) shared: Rc<RefCell<Shared>>,
    limits: Limits,
}

impl Engine {
    /// Loads a module: compiles and runs its main chunk. A module whose main
    /// chunk fails never runs until a successful [`reload`](Self::reload).
    pub fn load(
        source: &[u8],
        files: BTreeMap<String, Vec<u8>>,
        shared: Rc<RefCell<Shared>>,
        limits: Limits,
        now_ms: u64,
    ) -> (Self, Step) {
        let limits = held(limits);
        let (script, outcome) = Script::load(
            ServerApi::new(shared.clone()),
            source,
            files,
            limits.clone(),
            now_ms,
        );
        let step = step(&script, outcome);
        (
            Self {
                script,
                shared,
                limits,
            },
            step,
        )
    }

    /// Loads a module with its manifest, if it has one (`lua-server-api`
    /// 0.4.0): its settings are read from `shared`'s `config` against its
    /// `regions` before the main chunk runs, and their warnings start the
    /// load step. A manifest that is refused, or a map-bound setting with
    /// no valid value, leaves the module not running: the step is
    /// `disabled`, with the reason as its message.
    pub fn load_with(
        source: &[u8],
        files: BTreeMap<String, Vec<u8>>,
        shared: Rc<RefCell<Shared>>,
        limits: Limits,
        now_ms: u64,
        manifest: Option<Result<Manifest, SettingsError>>,
    ) -> (Self, Step) {
        shared.borrow_mut().mm.asked = asks_matchmaking(manifest.as_ref());
        let warnings = match read_settings(&shared, manifest) {
            Ok(w) => w,
            Err(e) => {
                let (mut engine, _) = Self::load(b"", BTreeMap::new(), shared, limits, now_ms);
                let _ = engine.script.unload(now_ms);
                let step = Step {
                    result: Err(Failure {
                        class: ErrorClass::Disabled,
                        message: e.to_string(),
                    }),
                    effects: Vec::new(),
                };
                return (engine, step);
            }
        };
        let (engine, mut step) = Self::load(source, files, shared, limits, now_ms);
        if step.result.is_ok() {
            step.effects.splice(0..0, warnings);
        }
        (engine, step)
    }

    /// Reloads with a manifest, as [`load_with`](Self::load_with) reads
    /// one. Settings that refuse keep the running version, as a failed main
    /// chunk does.
    pub fn reload_with(
        &mut self,
        source: &[u8],
        files: BTreeMap<String, Vec<u8>>,
        now_ms: u64,
        manifest: Option<Result<Manifest, SettingsError>>,
    ) -> Step {
        let old = self.shared.borrow().settings.clone();
        let old_asked = self.shared.borrow().mm.asked;
        self.shared.borrow_mut().mm.asked = asks_matchmaking(manifest.as_ref());
        let warnings = match read_settings(&self.shared, manifest) {
            Ok(w) => w,
            Err(e) => {
                let mut sh = self.shared.borrow_mut();
                sh.settings = old;
                sh.mm.asked = old_asked;
                return Step {
                    result: Err(Failure {
                        class: ErrorClass::Runtime,
                        message: e.to_string(),
                    }),
                    effects: Vec::new(),
                };
            }
        };
        let mut step = self.reload(source, files, now_ms);
        if step.result.is_ok() {
            step.effects.splice(0..0, warnings);
        } else {
            let mut sh = self.shared.borrow_mut();
            sh.settings = old;
            sh.mm.asked = old_asked;
        }
        step
    }

    /// The arena's own flag game was won by `freq`, `points` to each of its
    /// players: `flag.win`, unless this module runs the arena's flags.
    pub fn flag_win(&mut self, freq: u16, points: i64, now_ms: u64) -> Step {
        if self.flag_game().is_some() {
            return Step::values(Vec::new(), Vec::new());
        }
        self.fire(
            "flag.win",
            &[Value::Number(f64::from(freq)), Value::Number(points as f64)],
            now_ms,
        )
    }

    /// The module's shared data (players, saved data).
    pub fn shared(&self) -> &Rc<RefCell<Shared>> {
        &self.shared
    }

    /// Whether the module is running.
    pub fn is_running(&self) -> bool {
        self.script.is_running()
    }

    /// The instructions and wall-clock time the script's calls have taken
    /// since it was loaded, as the sandbox counts them.
    pub fn cost(&self) -> (u64, std::time::Duration) {
        (self.script.instructions(), self.script.cpu_time())
    }

    /// Why the module is not running, if it is not.
    pub fn disabled(&self) -> Option<&Failure> {
        self.script.disabled()
    }

    /// Whether the running module has a timer due at `now_ms`.
    pub fn timer_due(&self, now_ms: u64) -> bool {
        self.is_running() && self.script.timer_due(now_ms)
    }

    /// Whether the running module has a handler for `event`.
    pub fn handles(&self, event: &str) -> bool {
        self.is_running() && self.script.api().handler_count(event) > 0
    }

    /// Fires `event` with `args`. A request's values are `[allowed]`, a
    /// notice's are empty; a failing handler adds
    /// [`Out::HandlerError`] and the next one runs.
    pub fn fire(&mut self, event: &str, args: &[Value], now_ms: u64) -> Step {
        let request = api::is_request(event).unwrap_or(false);
        let mut allowed = true;
        let mut effects = Vec::new();
        // zone-link: only public chat reaches an owner script
        let withheld = event == "chat.message"
            && self.shared.borrow().owner_script
            && !matches!(args.get(1), Some(Value::String(k)) if k.as_slice() == b"public");
        let count = if self.is_running() && !withheld {
            self.script.api().handler_count(event)
        } else {
            0
        };
        for i in 0..count {
            if !self.is_running() {
                break;
            }
            let outcome = self.script.call_function(now_ms, |lua| {
                let f = api::handler(lua, event, i)?;
                let args = args
                    .iter()
                    .map(|a| a.to_lua(lua))
                    .collect::<oss_sandbox::mlua::Result<Vec<_>>>()?;
                Ok((f, MultiValue::from_vec(args)))
            });
            let mut s = step(&self.script, outcome);
            // a match the handler finished gets its on_end now
            self.mm_after(&mut s, now_ms);
            effects.extend(s.effects);
            match s.result {
                Ok(v) => {
                    if request && v.first() == Some(&Value::Bool(false)) {
                        allowed = false;
                    }
                }
                Err(f) if f.class == ErrorClass::Disabled => break,
                Err(f) => effects.push(Out::HandlerError(f.class)),
            }
        }
        let values = if request {
            vec![Value::Bool(allowed)]
        } else {
            Vec::new()
        };
        Step::values(values, effects)
    }

    /// A player touched a flag. Only the module running the flag game is
    /// asked (`flag.touch`); otherwise the arena's own flag game decides and
    /// the outcome is `[true]` with no effects.
    pub fn flag_touch(&mut self, player: Value, flag: Value, now_ms: u64) -> Step {
        if self.is_running() && self.flag_game().is_some() {
            self.fire("flag.touch", &[player, flag], now_ms)
        } else {
            Step::values(vec![Value::Bool(true)], Vec::new())
        }
    }

    /// A player used `?name args`: runs the module's command `name`, if the
    /// running version added it. The outcome is that of a notice.
    pub fn command(&mut self, name: &str, from: Value, args: &str, now_ms: u64) -> Step {
        if !self.is_running() || !self.script.api().commands().contains_key(name) {
            return Step::values(Vec::new(), Vec::new());
        }
        // since 0.12.0: below the command's level, its function does not run
        let pid = match &from {
            Value::Object(m) => match m.get("pid") {
                Some(Value::Number(n)) if (0.0..=f64::from(u16::MAX)).contains(n) => {
                    Some(*n as u16)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(pid) = pid
            && !self.script.api().may_use(name, pid)
        {
            return Step::values(
                Vec::new(),
                vec![Out::CommandDenied {
                    to: pid,
                    name: name.to_owned(),
                }],
            );
        }
        let outcome = self.script.call_function(now_ms, |lua| {
            let f = super::game::command_fn(lua, name)?;
            let args = vec![from.to_lua(lua)?, Value::str(args).to_lua(lua)?];
            Ok((f, MultiValue::from_vec(args)))
        });
        let mut s = step(&self.script, outcome);
        if let Err(f) = &s.result
            && f.class != ErrorClass::Disabled
        {
            s.effects.push(Out::HandlerError(f.class));
        }
        s.result = Ok(Vec::new());
        self.mm_after(&mut s, now_ms);
        s
    }

    /// The commands the running version added, name → help (none when it is
    /// not running).
    pub fn commands(&self) -> BTreeMap<String, String> {
        if self.is_running() {
            self.script.api().commands()
        } else {
            BTreeMap::new()
        }
    }

    /// The lowest level that may use the running version's command `name`,
    /// when it was added with one above `default` (0.12.0).
    pub fn command_level(&self, name: &str) -> Option<super::api::Level> {
        if self.is_running() {
            self.script.api().command_level(name)
        } else {
            None
        }
    }

    /// How many flags the running version's flag game has, if it runs one.
    pub fn flag_game(&self) -> Option<u16> {
        if self.is_running() {
            self.script.api().flag_game()
        } else {
            None
        }
    }

    /// Calls a global function (the vectors' `call` step).
    pub fn call(&mut self, name: &str, args: &[Value], now_ms: u64) -> Step {
        let outcome = self.script.call(name, args, now_ms);
        let mut s = step(&self.script, outcome);
        self.mm_after(&mut s, now_ms);
        s
    }

    /// Moves host time to `now_ms`, running due timers, then the `on_end`s
    /// of the matches they finished.
    pub fn advance_to(&mut self, now_ms: u64) -> Step {
        let outcome = self.script.advance_to(now_ms);
        let mut s = step(&self.script, outcome);
        self.mm_after(&mut s, now_ms);
        s
    }

    /// Reloads the module with new source. The new main chunk runs first;
    /// if it fails, the old version keeps running. Otherwise the old
    /// version's `module.unload` handlers run and the new version takes
    /// over, with its own handlers and timers and a clean overrun count,
    /// and the old version's running matches end as unrated draws (0.8.0).
    pub fn reload(&mut self, source: &[u8], files: BTreeMap<String, Vec<u8>>, now_ms: u64) -> Step {
        let (script, outcome) = Script::load(
            ServerApi::new(self.shared.clone()),
            source,
            files,
            self.limits.clone(),
            now_ms,
        );
        let mut first = step(&script, outcome);
        if first.result.is_err() {
            return first;
        }
        // the old version's handlers answer from its own NPC view, not the
        // new version's (whose handles they would read and change)
        let old = self.shared.borrow().npc_old.clone();
        let new = std::mem::replace(&mut self.shared.borrow_mut().npc, old);
        let unload = self.fire("module.unload", &[], now_ms);
        self.shared.borrow_mut().npc = new;
        first.effects.extend(without_hud(unload.effects));
        self.script = script;
        first.effects.extend(self.end_all_matches());
        first
    }

    /// Stops the module: its `module.unload` handlers run, its running
    /// matches end as unrated draws, then nothing more is called.
    pub fn unload(&mut self, now_ms: u64) -> Step {
        let mut s = self.fire("module.unload", &[], now_ms);
        s.effects = without_hud(s.effects);
        s.effects.extend(self.end_all_matches());
        let _ = self.script.unload(now_ms);
        s
    }
}

/// Whether a manifest asks for matchmaking in its `uses` (0.8.0).
fn asks_matchmaking(manifest: Option<&Result<Manifest, SettingsError>>) -> bool {
    manifest
        .and_then(|m| m.as_ref().ok())
        .is_some_and(|m| m.uses.iter().any(|u| u == "matchmaking"))
}

/// Reads a module's settings into `shared`, returning the warnings as
/// effects. Without a manifest there are none, and `settings` is empty.
fn read_settings(
    shared: &Rc<RefCell<Shared>>,
    manifest: Option<Result<Manifest, SettingsError>>,
) -> Result<Vec<Out>, SettingsError> {
    let Some(m) = manifest else {
        shared.borrow_mut().settings.clear();
        return Ok(Vec::new());
    };
    let m = m?;
    let read = {
        let mut sh = shared.borrow_mut();
        // an owner's rectangle is a region of the module's own
        let mut own = super::map::Regions::new();
        let config = super::map::with_rects(&m, &sh.config, &mut own);
        let mut all = (*sh.regions).clone();
        for (name, r) in &own {
            all.insert(name.clone(), r.clone());
        }
        sh.owner_regions = own;
        sh.regions = Rc::new(all);
        let names = sh.regions.keys().cloned().collect();
        settings::read(&m, &config, &names)?
    };
    shared.borrow_mut().settings = read.values;
    Ok(read
        .warnings
        .into_iter()
        .map(|(key, problem)| Out::SettingWarning { key, problem })
        .collect())
}

/// An unloading version's effects without `hud.state`, `hud.marker` and
/// `hud.track`: the version that would own them is going, so they would
/// outlive their module.
/// `module.unload`'s effects, less those that outlive the version: its HUD
/// state, and its NPC spawns and handle actions (0.10.0), whose handles
/// are the version's own and gone with it (a reload's new version numbers
/// its own from 1).
fn without_hud(effects: Vec<Out>) -> Vec<Out> {
    effects
        .into_iter()
        .filter(|o| !matches!(o, Out::HudState(_) | Out::HudMark { .. }) && !o.is_npc_change())
        .collect()
}

pub(super) fn step(script: &Script<ServerApi>, outcome: Outcome) -> Step {
    Step {
        effects: script.api().take(
            &outcome.effects,
            matches!(
                outcome.error(),
                Some(ErrorClass::Budget | ErrorClass::Memory)
            ),
        ),
        result: outcome.result,
    }
}

/// The `chat.message` kind for a chat the module may see, or `None` for one
/// it never hears of (private, other zones, channels, commands).
pub fn chat_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "public" => Some("public"),
        "team" => Some("team"),
        "freq" => Some("freq"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A main chunk well past the 256 interrupts where the sandbox first
    /// checks the wall clock.
    const HEAVY_LOAD: &[u8] = b"local s = 0 for i = 1, 5000 do s = s + i end";

    fn load(limits: Limits) -> Step {
        let shared = Rc::new(RefCell::new(Shared::default()));
        Engine::load(HEAVY_LOAD, BTreeMap::new(), shared, limits, 0).1
    }

    /// oss-server#553: a zone loads a module under [`LOAD_TIME`], not the
    /// 50 ms a call has. A call backstop of zero, which no call stays under,
    /// shows which one a load is held to without depending on how fast the
    /// machine is.
    #[test]
    fn a_zone_load_has_its_own_backstop() {
        let none_stays_under = Some(Duration::ZERO);
        let step = load(Limits {
            call_time: none_stays_under,
            ..Limits::default()
        });
        assert_eq!(
            step.result.err().map(|f| f.class),
            Some(ErrorClass::Budget),
            "the sandbox's default load is held to the call's backstop"
        );
        let step = load(Limits {
            call_time: none_stays_under,
            ..zone_limits()
        });
        assert!(step.result.is_ok(), "a zone load: {step:?}");
        assert_eq!(zone_limits().load_time, Some(LOAD_TIME));
        assert!(LOAD_TIME >= Duration::from_secs(1));
    }
}
