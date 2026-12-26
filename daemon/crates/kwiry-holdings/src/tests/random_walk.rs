//! Seeded random walks over the rig: holder passes in any order, authority
//! changes, storage, network and disk faults, and restarts. After every step
//! nothing removed is served and nothing unapproved was deleted. Once the
//! faults stop, all owed work finishes without a restart.

use super::*;
use crate::testkit::{Fault, Forced};
use std::collections::{BTreeMap, BTreeSet};

/// Chosen for what they reach. Without its fix, 7 and 15 stall on an
/// unconfirmed reservation and 1 keeps an uncertain report forever.
const SEEDS: [u64; 5] = [1, 4, 7, 15, 16];
const STEPS: usize = 70;
const ROOMS: usize = 5;
/// Healthy passes allowed for the owed work, two minutes apart.
const DRAIN_PASSES: usize = 80;
const LEASE_MS: u64 = 900_000;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % n
    }
}

/// How often the walks reached what they are meant to exercise.
#[derive(Debug, Default)]
struct Reached {
    restarts: usize,
    unconfirmed: usize,
    by_obligation: usize,
    by_release: usize,
}

struct Walk {
    _dir: TempDir,
    rig: Rig,
    seed: u64,
    trace: Vec<String>,
    /// Holdings by room, until the authority removes them.
    listed: BTreeMap<String, String>,
    /// Rooms the authority lists `active`.
    active: BTreeSet<String>,
    /// Rooms the newest admitted list showed `active`.
    admitted: BTreeSet<String>,
    applied_at: Option<u64>,
    /// Room by obligation, and approved units by release instruction.
    obligations: BTreeMap<String, String>,
    approved: BTreeMap<String, BTreeSet<String>>,
    deletions: usize,
    reports: usize,
    accepted: BTreeMap<String, crate::wire::ReportState>,
    reached: Reached,
}

impl Walk {
    fn new(seed: u64) -> Self {
        let (dir, rig) = rig();
        let mut listed = BTreeMap::new();
        for n in 0..ROOMS {
            let room = format!("res-{n}");
            rig.store.hold(PLAIN, &room, true, 2);
            rig.purger.add(PLAIN, &room, 2);
            let holding = rig.authority.state().add_active(PLAIN, &room);
            listed.insert(room, holding);
        }
        rig.purger.add_unattributable();
        Self {
            _dir: dir,
            rig,
            seed,
            trace: Vec::new(),
            active: listed.keys().cloned().collect(),
            listed,
            admitted: BTreeSet::new(),
            applied_at: None,
            obligations: BTreeMap::new(),
            approved: BTreeMap::new(),
            deletions: 0,
            reports: 0,
            accepted: BTreeMap::new(),
            reached: Reached::default(),
        }
    }

    #[track_caller]
    fn check(&self, holds: bool, what: &str) {
        let recent = &self.trace[self.trace.len().saturating_sub(25)..];
        assert!(
            holds,
            "seed {}, step {}: {what}\n{}",
            self.seed,
            self.trace.len(),
            recent.join("\n")
        );
    }

    fn mono(&self) -> u64 {
        use crate::clock::Clock;
        self.rig.clock.mono_ms()
    }

    /// One pass of kind `which`, as a host's loop would run it.
    fn pass(&mut self, which: usize) {
        let entry = match which {
            0 => {
                let outcome = self.rig.relist();
                if matches!(
                    outcome,
                    ListOutcome::Applied(_) | ListOutcome::ApplyFailed { .. }
                ) {
                    self.admitted = self.active.clone();
                }
                if matches!(outcome, ListOutcome::Applied(_)) {
                    self.applied_at = Some(self.mono());
                }
                format!("list {outcome:?}")
            }
            1 => format!("purge {:?}", self.rig.purge()),
            2 => format!("report {:?}", self.rig.report()),
            3 => format!("status {:?}", self.rig.status()),
            _ => format!("release {:?}", self.rig.release()),
        };
        self.trace.push(entry.chars().take(160).collect());
        if self.rig.holder().reservation_pending() {
            self.reached.unconfirmed += 1;
        }
    }

    /// A human approves exactly the units of the last accepted report.
    fn approve(&mut self) {
        let digest = {
            let state = self.rig.authority.state();
            if !state.instructions.is_empty() {
                return;
            }
            state.accepted_digests.last().cloned()
        };
        let manifest = digest
            .as_ref()
            .and_then(|digest| self.rig.holder().retained_manifest(digest).unwrap());
        if let (Some(digest), Some(units)) = (digest, manifest)
            && !units.is_empty()
        {
            let count = u64::try_from(units.len()).unwrap();
            let id = self.rig.authority.state().issue_release(&digest, count);
            self.trace.push(format!("approve {id} for {count}"));
            self.approved.insert(id, units.into_keys().collect());
        }
    }

    /// The authority retires a room, or drops it from the list outright.
    fn take_away(&mut self, rng: &mut Rng, retire: bool) {
        let rooms = if retire {
            self.active.iter().cloned().collect::<Vec<_>>()
        } else {
            self.listed.keys().cloned().collect()
        };
        let Some(room) = rooms.get(rng.below(rooms.len().max(1))).cloned() else {
            return;
        };
        // One room stays, so that serving can be seen to resume.
        if self.active.len() == 1 && self.active.contains(&room) {
            return;
        }
        self.active.remove(&room);
        if retire {
            let obligation = self.rig.authority.state().retire(&self.listed[&room]);
            self.obligations.insert(obligation, room.clone());
        } else {
            let holding = self.listed.remove(&room).unwrap();
            self.rig.authority.state().remove(&holding);
        }
        self.trace.push(format!("retire={retire} {room}"));
    }

    fn fault(&mut self, rng: &mut Rng) {
        let kind = rng.below(12);
        let rig = &self.rig;
        match kind {
            0..=2 => {
                let mut authority = rig.authority.state();
                let forced = match rng.below(5) {
                    0 => Forced::Unreachable,
                    1 => Forced::Timeout,
                    2 => Forced::Response(authority.problem_answer(429, "rate_limited", None)),
                    3 => Forced::Response(authority.problem_answer(
                        503,
                        "authority_epoch_mismatch",
                        None,
                    )),
                    _ => Forced::Response(authority.problem_answer(
                        503,
                        "lifecycle_unavailable",
                        None,
                    )),
                };
                authority.forced.push_back(forced);
            }
            3..=5 => rig.purger.view().fail_reserve = true,
            6 => rig.store.view().fail_publish = true,
            7 => {
                let units: Vec<String> = rig.purger.view().units.keys().cloned().collect();
                let unit = units[rng.below(units.len())].clone();
                let mut view = rig.purger.view();
                if rng.below(2) == 0 {
                    view.fail_delete.insert(unit);
                } else {
                    view.units.get_mut(&unit).unwrap().open_handles = 1;
                }
            }
            8 => match rng.below(3) {
                0 => rig.purger.view().fail_detach = true,
                1 => rig.purger.view().fail_barrier = true,
                _ => rig.purger.view().fail_census = true,
            },
            9 => {
                rig.authority.state().drop_acks = 1;
                rig.authority.state().drop_status_acks = 1;
            }
            _ => {
                let mut plan = vec![Fault::Pass; rng.below(4)];
                plan.push(if rng.below(4) == 0 {
                    Fault::AfterRename
                } else {
                    Fault::BeforeRename
                });
                if rng.below(4) == 0 {
                    plan.push(Fault::BeforeRename);
                }
                rig.io_faults.plan(plan);
            }
        }
        self.trace.push(format!("fault {kind}"));
    }

    fn clear_faults(&mut self) {
        self.rig.io_faults.clear();
        self.rig.store.view().fail_publish = false;
        {
            let mut authority = self.rig.authority.state();
            authority.forced.clear();
            authority.drop_acks = 0;
            authority.drop_status_acks = 0;
        }
        let mut view = self.rig.purger.view();
        view.fail_reserve = false;
        view.fail_detach = false;
        view.fail_barrier = false;
        view.fail_census = false;
        view.fail_delete.clear();
        for unit in view.units.values_mut() {
            unit.open_handles = 0;
        }
        drop(view);
        self.trace.push("faults cleared".into());
    }

    /// A new process; its start-up confirms a recorded reservation once.
    fn restart(&mut self) {
        if self.rig.restart().is_err() {
            self.rig.io_faults.clear();
            self.rig.restart().unwrap();
        }
        self.admitted.clear();
        self.applied_at = None;
        self.reached.restarts += 1;
        let honored = self.rig.honor();
        self.trace.push(format!("restart, honored {honored:?}"));
    }

    fn check_safety(&mut self) {
        let now = self.mono();
        for n in 0..ROOMS {
            let room = format!("res-{n}");
            if self.rig.gate().check(&room).is_ok() {
                self.check(self.admitted.contains(&room), "a removed room is served");
                let leased = self.applied_at.is_some_and(|at| now - at < LEASE_MS);
                self.check(leased, "a room is served without a live lease");
            }
        }
        let (deletions, refused) = {
            let view = self.rig.purger.view();
            let new: Vec<_> = view.deletions[self.deletions..]
                .iter()
                .map(|(unit, by)| {
                    let owner = view.units[unit].attribution.clone().map(|key| key.id);
                    (unit.clone(), by.clone(), owner)
                })
                .collect();
            (new, view.refused.clone())
        };
        self.check(
            refused.is_empty(),
            "the holder asked for a refused deletion",
        );
        self.deletions += deletions.len();
        for (unit, by, owner) in deletions {
            let allowed = if let Some(units) = self.approved.get(&by) {
                self.reached.by_release += 1;
                units.contains(&unit)
            } else {
                self.reached.by_obligation += 1;
                owner.is_some() && self.obligations.get(&by) == owner.as_ref()
            };
            self.check(allowed, "a unit was deleted without approval");
        }
        let reports: Vec<_> = self.rig.authority.state().reports[self.reports..].to_vec();
        self.reports += reports.len();
        for (claims, _) in reports.iter().filter(|(_, status)| *status == 200) {
            let obligation = claims["obligation_id"].as_str().unwrap();
            let state = crate::wire::ReportState::from_wire(claims["state"].as_str().unwrap());
            let before = self.accepted.insert(obligation.to_owned(), state.unwrap());
            self.check(before <= state, "an accepted report went backwards");
            if state == Some(crate::wire::ReportState::Complete) {
                let left = self
                    .rig
                    .purger
                    .present_of(PLAIN, &self.obligations[obligation]);
                self.check(left == 0, "`complete` was reported over remaining data");
            }
        }
    }

    /// What is still owed, or `None` when everything is finished.
    fn owed(&mut self) -> Option<String> {
        for (room, holding) in &self.listed {
            if self.active.contains(room) {
                if let Err(refusal) = self.rig.gate().check(room) {
                    return Some(format!("{room} is not served: {refusal:?}"));
                }
            } else if self.rig.authority.state().obligation_state(holding) != "complete" {
                return Some(format!("{room} is not reported complete"));
            }
        }
        if !self.rig.authority.state().instructions.is_empty() {
            return Some("a release is unanswered".into());
        }
        let kept = |unit: &crate::testkit::PurgerUnit| {
            unit.attribution
                .as_ref()
                .is_some_and(|key| self.active.contains(&key.id))
        };
        if self
            .rig
            .purger
            .view()
            .units
            .values()
            .any(|unit| unit.present && !kept(unit))
        {
            return Some("removed data is still held".into());
        }
        let uncertain = &self.rig.holder().state().obligations.uncertain;
        (!uncertain.is_empty()).then(|| "an uncertain report is unresolved".into())
    }

    fn run(mut self) -> Reached {
        let mut rng = Rng(self.seed);
        self.pass(0);
        for _ in 0..STEPS {
            let wait = [500, 5_000, 20_000, 70_000, 310_000, 950_000][rng.below(6)];
            self.rig.advance(wait);
            match rng.below(40) {
                0..=6 => self.pass(0),
                7..=20 => {
                    let which = 1 + rng.below(4);
                    self.pass(which);
                }
                21..=23 => {
                    self.approve();
                    // Often the purger then cannot confirm the reservation.
                    if rng.below(2) == 0 {
                        self.rig.purger.view().fail_reserve = true;
                        self.trace.push("fault reserve".into());
                    }
                }
                24 | 25 => self.take_away(&mut rng, true),
                26 => self.take_away(&mut rng, false),
                27 => {
                    self.rig.purger.add_unattributable();
                }
                28..=34 => self.fault(&mut rng),
                35 | 36 => self.clear_faults(),
                _ => self.restart(),
            }
            if self.rig.holder().fail_stopped() {
                self.restart();
            }
            self.check_safety();
        }
        // The faults stop. No restart: the running process must recover.
        self.clear_faults();
        for _ in 0..DRAIN_PASSES {
            self.rig.advance(120_000);
            for which in 0..5 {
                self.pass(which);
                self.check_safety();
            }
            if self.owed().is_none() {
                return self.reached;
            }
            self.approve();
        }
        let owed = self.owed();
        self.check(owed.is_none(), &format!("work never finished: {owed:?}"));
        self.reached
    }
}

#[test]
fn random_passes_faults_and_restarts_stay_safe_and_finish() {
    let mut total = Reached::default();
    // Each step waits on real file syncs, so the walks run side by side.
    let walks = SEEDS.map(|seed| (seed, std::thread::spawn(move || Walk::new(seed).run())));
    for (seed, walk) in walks {
        let reached = walk
            .join()
            .unwrap_or_else(|_| panic!("seed {seed} failed; its steps are printed above"));
        println!("seed {seed}: {reached:?}");
        total.restarts += reached.restarts;
        total.unconfirmed += reached.unconfirmed;
        total.by_obligation += reached.by_obligation;
        total.by_release += reached.by_release;
    }
    println!("total: {total:?}");
    assert!(
        total.restarts > 0
            && total.unconfirmed > 0
            && total.by_obligation > 0
            && total.by_release > 0,
        "the walks no longer reach every case: {total:?}"
    );
}
