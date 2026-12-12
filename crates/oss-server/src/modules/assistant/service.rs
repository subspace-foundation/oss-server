//! One request, from the owner's words to checked changes: names scrubbed,
//! the request built, the call reserved in the ledger before it is made,
//! the provider asked, the cost recorded, the answer checked against the
//! catalogue. It never applies anything.

use std::sync::{Arc, Mutex};

use super::catalogue::Catalogue;
use super::ledger::{Caps, Ledger, Nano, Refusal};
use super::prompt::{self, Turn};
use super::provider::{Answer, Provider};
use super::scrub::scrub;
use super::validate::{self, Accepted, Dropped};

/// The longest request sent to the provider.
pub const MAX_REQUEST_CHARS: usize = 240;
/// At most this many earlier turns go with a request.
pub const MAX_HISTORY: usize = 6;

/// One request. `owner` and `arena` are for the ledger only: they never
/// reach the provider. `values` are the arena's values of the catalogue's
/// settings, read on the game thread. `names` are replaced in the words and
/// the history before anything is sent (players in the zone, squads,
/// owners, staff); the owner's and the arena's own names always are.
#[derive(Debug, Clone, Default)]
pub struct Ask {
    pub owner: String,
    pub arena: String,
    pub words: String,
    pub values: Vec<(String, String, String)>,
    pub history: Vec<Turn>,
    pub names: Vec<String>,
}

impl Ask {
    fn value(&self, section: &str, key: &str) -> Option<String> {
        self.values
            .iter()
            .find(|(s, k, _)| s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key))
            .map(|(_, _, v)| v.clone())
    }
}

/// How a request went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The provider answered: `accepted` is empty for a question.
    Ok {
        say: String,
        accepted: Vec<Accepted>,
        dropped: Vec<Dropped>,
        /// The scrubbed words, to remember as a turn.
        words: String,
    },
    /// No key, or the limits turn it off.
    Off,
    /// Empty or too long: nothing was sent.
    BadRequest(&'static str),
    /// A limit refused it: nothing was sent.
    Refused(Refusal),
    /// The provider failed or answered in the wrong shape.
    Failed,
}

/// The assistant's service, shared by the zone and its requests.
pub struct Service {
    pub provider: Option<Arc<dyn Provider>>,
    pub ledger: Arc<Mutex<Ledger>>,
    /// Unix seconds now.
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Service {
    /// Whether a key is set and the limits allow use at all.
    pub fn is_on(&self, caps: &Caps) -> bool {
        self.provider.is_some() && !caps.is_off()
    }

    /// Asks the provider for `ask` under `caps`, checking the answer against
    /// `catalogue`.
    pub async fn ask(&self, catalogue: &Catalogue, caps: &Caps, ask: Ask) -> Outcome {
        let Some(provider) = self.provider.clone().filter(|_| !caps.is_off()) else {
            return Outcome::Off;
        };
        let words = prompt::clean(&ask.words, usize::MAX);
        if words.is_empty() {
            return Outcome::BadRequest("Say what you would like changed.");
        }
        if words.chars().count() > MAX_REQUEST_CHARS {
            return Outcome::BadRequest("Please keep it under 240 characters.");
        }
        let mut names = ask.names.clone();
        names.push(ask.owner.clone());
        names.push(ask.arena.clone());
        let words = scrub(&words, &names);
        let skip = ask.history.len().saturating_sub(MAX_HISTORY);
        let history: Vec<Turn> = ask.history[skip..]
            .iter()
            .map(|t| Turn {
                request: scrub(&t.request, &names),
                answer: scrub(&t.answer, &names),
            })
            .collect();
        let current = |s: &str, k: &str| ask.value(s, k);
        let request = prompt::build(catalogue, &current, &history, &words);
        let worst = caps.worst_case(request.chars());
        let now = (self.clock)();
        let id = {
            let mut l = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            match l.reserve(&ask.owner, &ask.arena, provider.model(), worst, caps, now) {
                Ok(id) => id,
                Err(r) => return Outcome::Refused(r),
            }
        };
        let answer = provider.propose(request, caps.max_output_tokens).await;
        {
            let mut l = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            l.finish(
                &id,
                &ask.owner,
                answer.usage,
                cost(caps, worst, &answer),
                (self.clock)(),
            );
        }
        let Some(p) = answer.proposal else {
            return Outcome::Failed;
        };
        let (accepted, dropped) = validate::validate(catalogue, &current, &p.changes);
        Outcome::Ok {
            say: p.say,
            accepted,
            dropped,
            words,
        }
    }
}

/// What a call cost, for the ledger: its reported usage, or `None` to keep
/// it at its worst case. Each earlier attempt (a retry after a timeout)
/// counts at the worst case, since the provider may still have billed it.
pub fn cost(caps: &Caps, worst: Nano, a: &Answer) -> Option<Nano> {
    let last = a.usage.map(|(i, o)| caps.cost(i, o));
    let earlier = u64::from(a.calls.saturating_sub(1));
    if earlier == 0 {
        return last;
    }
    Some(
        earlier
            .saturating_mul(worst)
            .saturating_add(last.unwrap_or(worst)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::assistant::prompt::{Proposal, Request};
    use crate::modules::assistant::provider::Proposing;
    use crate::modules::assistant::validate::Proposed;
    use crate::modules::zonelink::writes::OwnerPolicy;

    struct Fake {
        seen: Arc<Mutex<Vec<Request>>>,
        answer: Answer,
    }

    impl Provider for Fake {
        fn model(&self) -> &str {
            "fake"
        }
        fn propose(&self, request: Request, _: u32) -> Proposing {
            self.seen.lock().expect("lock").push(request);
            let a = self.answer.clone();
            Box::pin(async move { a })
        }
    }

    fn cat() -> Catalogue {
        let p = OwnerPolicy::from_settings(|k| match k {
            "OwnerWrites" => Some("settings".into()),
            "OwnerSettings" => Some("Ship1:InitialSpeed int 0 5000".into()),
            _ => None,
        })
        .0;
        Catalogue::from_policy(&p)
    }

    fn proposal(value: &str) -> Option<Proposal> {
        Some(Proposal {
            say: "Done.".into(),
            changes: vec![Proposed {
                section: "Ship1".into(),
                key: "InitialSpeed".into(),
                value: value.into(),
                why: String::new(),
            }],
        })
    }

    fn rig(answer: Answer) -> (Service, Arc<Mutex<Vec<Request>>>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "assistant-service-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = Service {
            provider: Some(Arc::new(Fake {
                seen: seen.clone(),
                answer,
            })),
            ledger: Arc::new(Mutex::new(Ledger::open(&path))),
            clock: Arc::new(|| 1_797_076_800),
        };
        (s, seen, path)
    }

    fn ask(words: &str) -> Ask {
        Ask {
            owner: "Nova".into(),
            arena: "duel".into(),
            words: words.into(),
            values: vec![("Ship1".into(), "InitialSpeed".into(), "2000".into())],
            history: vec![Turn {
                request: "ask Vega first".into(),
                answer: "Vega? ok".into(),
            }],
            names: vec!["Vega".into()],
        }
    }

    #[tokio::test]
    async fn names_never_reach_the_provider_and_the_answer_is_checked() {
        let (s, seen, path) = rig(Answer {
            proposal: proposal("2500"),
            usage: Some((100, 10)),
            calls: 1,
        });
        let out = s
            .ask(
                &cat(),
                &Caps::default(),
                ask("make Nova and vega faster in duel"),
            )
            .await;
        let Outcome::Ok {
            accepted, words, ..
        } = out
        else {
            panic!("{out:?}")
        };
        assert_eq!(accepted[0].before.as_deref(), Some("2000"));
        assert_eq!(words, "make [pilot] and [pilot] faster in [pilot]");
        let sent = seen.lock().expect("lock")[0].clone();
        let all = format!("{}{}{}", sent.instructions, sent.catalogue, sent.input).to_lowercase();
        for n in ["nova", "vega", "duel"] {
            assert!(!all.contains(n), "{n} reached the provider");
        }
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn too_long_empty_off_and_refused_send_nothing() {
        let (s, seen, path) = rig(Answer {
            proposal: proposal("2500"),
            usage: None,
            calls: 1,
        });
        let caps = Caps::default();
        assert!(matches!(
            s.ask(&cat(), &caps, ask(&"x".repeat(241))).await,
            Outcome::BadRequest(_)
        ));
        assert!(matches!(
            s.ask(&cat(), &caps, ask("  \n ")).await,
            Outcome::BadRequest(_)
        ));
        let off = Caps {
            daily: 0,
            ..Caps::default()
        };
        assert_eq!(s.ask(&cat(), &off, ask("faster")).await, Outcome::Off);
        let none = Caps {
            per_owner_per_hour: 1,
            ..Caps::default()
        };
        assert!(matches!(
            s.ask(&cat(), &none, ask("faster")).await,
            Outcome::Ok { .. }
        ));
        assert_eq!(
            s.ask(&cat(), &none, ask("faster")).await,
            Outcome::Refused(Refusal::OwnerHourly)
        );
        assert_eq!(
            seen.lock().expect("lock").len(),
            1,
            "only the one allowed call was sent"
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn every_call_is_counted_retries_at_their_worst() {
        let (s, _, path) = rig(Answer {
            proposal: None,
            usage: None,
            calls: 1,
        });
        let caps = Caps::default();
        assert_eq!(s.ask(&cat(), &caps, ask("faster")).await, Outcome::Failed);
        let (day, _) = s.ledger.lock().expect("lock").spent(1_797_076_800);
        assert!(day > 0, "a failed call keeps its worst case");
        let a = Answer {
            proposal: None,
            usage: Some((1000, 100)),
            calls: 2,
        };
        assert_eq!(cost(&caps, 7, &a), Some(7 + caps.cost(1000, 100)));
        assert_eq!(
            cost(
                &caps,
                7,
                &Answer {
                    calls: 2,
                    usage: None,
                    proposal: None
                }
            ),
            Some(14)
        );
        assert_eq!(
            cost(
                &caps,
                7,
                &Answer {
                    calls: 1,
                    usage: None,
                    proposal: None
                }
            ),
            None
        );
        let _ = std::fs::remove_file(path);
    }
}
