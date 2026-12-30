//! Live swap (zone-link 0.45.0 and 0.46.0): the `live_swaps` vectors of
//! `zone-link/live-swaps.json`, run against the schedule the zone keeps
//! ([`oss_server::modules::level_swap::Swaps`]), driven by a millisecond
//! clock. The file is copied unchanged from `conformance/vectors/` of
//! subspace-foundation/subspace-extensions at commit
//! `f288dc2f7f95fb2e8d94bcf82c05fb8bb4bfea0c` (zone-link 0.46.0 as 0.47.2
//! has it). The `LEVEL_FILE` frame's own `decode` and `encode` vectors run
//! in oss-core's `oss-proto`; its `level_files` vectors are a client's.

use std::collections::BTreeMap;

use oss_server::modules::level_swap::{Files, Send, Sha, Swaps};
use serde_json::{Value, json};

fn sha(v: &Value) -> Option<Sha> {
    let s = v.as_str()?;
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn hex(s: &Sha) -> String {
    s.iter().map(|b| format!("{b:02x}")).collect()
}

struct Commit {
    at: u64,
    arena: String,
    name: String,
    sha: Option<Sha>,
}

struct Client {
    pid: u16,
    granted: bool,
    arena: String,
    entered: u64,
    left: Option<u64>,
    taken: u64,
}

/// The files of `arena` as settled by `files` and every commit at or before
/// `at`.
fn settled_at(initial: &Value, commits: &[Commit], arena: &str, at: u64) -> Files {
    let mut files: Files = initial[arena]
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(n, s)| Some((n.clone(), sha(s)?)))
                .collect()
        })
        .unwrap_or_default();
    for c in commits.iter().filter(|c| c.arena == arena && c.at <= at) {
        match c.sha {
            Some(s) => files.insert(c.name.clone(), s),
            None => files.remove(&c.name),
        };
    }
    files
}

fn live_swaps(input: &Value) -> Value {
    let commits: Vec<Commit> = input["commits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Commit {
            at: c["at"].as_u64().expect("at"),
            arena: c["arena"].as_str().expect("arena").to_owned(),
            name: c["name"].as_str().expect("name").to_owned(),
            sha: sha(&c["sha256"]),
        })
        .collect();
    let clients: Vec<Client> = input["clients"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let entered = c["entered"].as_u64().expect("entered");
            Client {
                pid: u16::try_from(c["pid"].as_u64().expect("pid")).expect("pid"),
                granted: c["granted"].as_bool().expect("granted"),
                arena: c["arena"].as_str().expect("arena").to_owned(),
                entered,
                left: c["left"].as_u64(),
                taken: c["taken"].as_u64().unwrap_or(entered),
            }
        })
        .collect();
    let initial = &input["files"];
    let mut swaps = Swaps::new();
    let mut arenas: Vec<String> = commits
        .iter()
        .map(|c| c.arena.clone())
        .chain(clients.iter().map(|c| c.arena.clone()))
        .collect();
    arenas.sort();
    arenas.dedup();
    for a in &arenas {
        swaps.set_settled(a, settled_at(initial, &[], a, 0));
    }
    let last = commits
        .iter()
        .map(|c| c.at)
        .chain(
            clients
                .iter()
                .flat_map(|c| [Some(c.entered), c.left])
                .flatten(),
        )
        .max()
        .unwrap_or(0);
    let mut sends: Vec<Send> = Vec::new();
    // every millisecond, until the last waiting send has gone
    let mut t = 0;
    while t <= last || swaps.next_due().is_some() {
        // a client that leaves at t is not in the arena at t
        for c in clients.iter().filter(|c| c.left == Some(t)) {
            swaps.leave(c.pid);
        }
        // commits at one moment count together, before that moment's send
        let mut touched: Vec<&str> = Vec::new();
        for c in commits.iter().filter(|c| c.at == t) {
            swaps.set_file(&c.arena, &c.name, c.sha);
            touched.push(&c.arena);
        }
        touched.sort();
        touched.dedup();
        let mut now = swaps.due(t);
        for a in touched {
            now.extend(swaps.poke(t, a));
        }
        // a client that enters at t is not in the arena at t: what changed
        // since its files were taken is its catch-up
        for c in clients.iter().filter(|c| c.entered == t && c.granted) {
            let held = settled_at(initial, &commits, &c.arena, c.taken);
            now.extend(swaps.enter(t, c.pid, &c.arena, held));
        }
        now.sort_by(|a, b| (&a.arena, &a.name, a.seq).cmp(&(&b.arena, &b.name, b.seq)));
        sends.extend(now);
        t += 1;
        assert!(t < last + 100_000, "the schedule never settles");
    }
    let sends: Vec<Value> = sends
        .iter()
        .map(|s| {
            json!({
                "at": s.at,
                "arena": s.arena,
                "name": s.name,
                "seq": s.seq,
                "action": if s.sha256.is_some() { "swap" } else { "remove" },
                "sha256": s.sha256.as_ref().map(hex),
                "to": s.to,
            })
        })
        .collect();
    json!({ "ok": { "sends": sends } })
}

#[test]
fn live_swaps_vectors() {
    let file: Value =
        serde_json::from_str(include_str!("vectors/extensions/zone-link/live-swaps.json"))
            .expect("json");
    assert_eq!(file["spec_version"], "0.46.0");
    let cases = file["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 20);
    let mut failed: BTreeMap<String, (Value, Value)> = BTreeMap::new();
    for c in cases {
        assert_eq!(c["op"], "live_swaps");
        let got = live_swaps(&c["input"]);
        if got != c["expect"] {
            failed.insert(
                c["id"].as_str().unwrap_or("?").to_owned(),
                (got, c["expect"].clone()),
            );
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}
