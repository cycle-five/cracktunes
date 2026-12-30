//! The resolver: one bot-wide line for lookups.
//!
//! Every `/play` lookup goes through [`Resolver::run`]. At most `limit` run at
//! once, whoever asked; the rest wait, and who goes next is chosen by
//! [`Schedule`]: servers take turns, and inside a server the people who are
//! waiting take turns, a person's single track before their list jobs. The
//! songs of a list that will not play for a while are [`Kind::Fill`]: they wait
//! for everyone else's jobs, and never hold more than half the slots. The
//! resolver keeps the last [`KEPT`] finished jobs with their timings, can
//! cancel a server's jobs, and can be snapshotted for a view.
//!
//! All state sits behind ONE std `Mutex`, never held across an `.await`. A job
//! is finished by exactly one path, [`State::end`], which is idempotent: the
//! drop guard of the `run` future, a cancel, and the normal finish all call it,
//! so a slot is freed once and whatever ends the job.

use crate::music::{
    lookup::{Backend, Found, Lookup, LookupError},
    view::Requester,
};
use crack_common::errors::CrackedError;
use crack_metrics::LookupKind;
use futures::FutureExt;
use serenity::all::GuildId;
use std::{
    collections::HashSet,
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

/// How long one lookup may hold a slot.
pub const LOOKUP_LIMIT: Duration = Duration::from_secs(60);
/// What a caller is told when the lookup itself panicked.
pub const LOOKUP_CRASHED: &str =
    "The lookup failed unexpectedly. Try again, or try a different search.";
/// How many finished jobs are kept.
pub const KEPT: usize = 500;

/// One job's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(Uuid);

impl JobId {
    fn fresh() -> Self {
        Self(Uuid::new_v4())
    }

    #[must_use]
    pub fn get(self) -> Uuid {
        self.0
    }
}

/// What a job is, in the order one person's waiting jobs start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// One track asked for by hand.
    Single,
    /// A list's track that plays soon.
    List,
    /// A list's track that plays later. It starts only when nothing of the
    /// other two waits, in any server.
    Fill,
}

impl Kind {
    fn label(self) -> LookupKind {
        match self {
            Self::Single => LookupKind::Single,
            Self::List => LookupKind::List,
            Self::Fill => LookupKind::Fill,
        }
    }
}

/// Who asked for a lookup and what for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub guild: GuildId,
    pub owner: Requester,
    pub kind: Kind,
    /// The block of queue places this job belongs to, if any.
    pub block: Option<Uuid>,
    /// The queue place held for its track, if any.
    pub place: Option<Uuid>,
    /// What the lookup is for, as a person would name it.
    pub label: String,
}

/// How a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Found,
    NotFound,
    TimedOut,
    Cancelled,
    /// The caller's future went away before the job ended.
    Dropped,
}

/// One finished job.
#[derive(Debug, Clone)]
pub struct Record {
    pub id: JobId,
    pub job: Job,
    pub submitted: Instant,
    /// `None`: it never got a slot.
    pub started: Option<Instant>,
    pub finished: Instant,
    pub outcome: Outcome,
}

/// One job in a snapshot.
#[derive(Debug, Clone)]
pub struct JobView {
    pub id: JobId,
    pub job: Job,
    /// A waiting job: its age. A running one: how long it waited for its slot.
    pub waited: Duration,
    /// `None` while waiting; how long it has held its slot while running.
    pub ran: Option<Duration>,
}

/// The resolver at one moment.
#[derive(Debug, Clone)]
pub struct ResolverView {
    pub limit: usize,
    /// Oldest start first.
    pub running: Vec<JobView>,
    /// Oldest submission first.
    pub waiting: Vec<JobView>,
    /// The last [`KEPT`] finished jobs, oldest first.
    pub recent: Vec<Record>,
}

/// Why [`Resolver::run`] gave no track.
#[derive(Debug)]
pub enum RunError {
    /// [`Resolver::cancel_guild`] ended the job.
    Cancelled,
    /// The lookup failed; a timeout is `Lookup(LookupError::TimedOut)`.
    Lookup(LookupError),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("The lookup was cancelled"),
            Self::Lookup(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for RunError {}

/// One person's waiting jobs, in the order they start.
struct OwnerQueue {
    owner: Requester,
    /// The tick of this person's last start in this server's backlog; 0 if none.
    last: u64,
    jobs: BTreeMap<(Kind, u64), JobId>,
}

/// One server's waiting people.
struct GuildQueue {
    guild: GuildId,
    /// The tick of this server's last start; 0 if it never had one.
    last: u64,
    /// In arrival order. A person with no jobs left stays, so their last turn
    /// is remembered while the server still has a backlog.
    owners: Vec<OwnerQueue>,
}

impl OwnerQueue {
    /// Whether this person has a job to start: any at all, or one that is not
    /// a [`Kind::Fill`]. Their fills are last, so the first job tells.
    fn has_job(&self, fills: bool) -> bool {
        self.jobs
            .first_key_value()
            .is_some_and(|((kind, _), _)| fills || *kind != Kind::Fill)
    }
}

impl GuildQueue {
    fn waiting(&self) -> usize {
        self.owners.iter().map(|o| o.jobs.len()).sum()
    }
}

/// Who starts next. Pure and synchronous: it holds ids and chooses, nothing
/// more.
///
/// Fairness is by turns. [`Schedule::pop`] takes the server that started a job
/// longest ago (one that never has, in arrival order, goes first), and inside it
/// the person who did, and gives them their first job: `Single` before `List`,
/// then in submission order. A server or person that just started a job is thus
/// behind everyone else who is waiting, and a newcomer is ahead of everyone who
/// has had a turn. A server is remembered after its backlog empties, so
/// submitting again does not buy it back to the front.
#[derive(Default)]
pub struct Schedule {
    /// Servers with waiting jobs, in arrival order.
    guilds: Vec<GuildQueue>,
    /// The tick of each server's last start.
    served: HashMap<GuildId, u64>,
    tick: u64,
    seq: u64,
}

impl Schedule {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Put a job in line.
    pub fn push(&mut self, id: JobId, guild: GuildId, owner: Requester, kind: Kind) {
        self.seq += 1;
        let key = (kind, self.seq);
        let gi = match self.guilds.iter().position(|g| g.guild == guild) {
            Some(i) => i,
            None => {
                self.guilds.push(GuildQueue {
                    guild,
                    last: self.served.get(&guild).copied().unwrap_or(0),
                    owners: Vec::new(),
                });
                self.guilds.len() - 1
            },
        };
        let owners = &mut self.guilds[gi].owners;
        let oi = match owners.iter().position(|o| o.owner == owner) {
            Some(i) => i,
            None => {
                owners.push(OwnerQueue {
                    owner,
                    last: 0,
                    jobs: BTreeMap::new(),
                });
                owners.len() - 1
            },
        };
        owners[oi].jobs.insert(key, id);
    }

    /// The job that starts next; the server and person it belonged to go to
    /// the back of their turns. A [`Kind::Fill`] only when no other job waits
    /// anywhere, and only if `fills` allows one.
    pub fn pop(&mut self, fills: bool) -> Option<JobId> {
        self.pop_from(false)
            .or_else(|| fills.then(|| self.pop_from(true)).flatten())
    }

    fn pop_from(&mut self, fills: bool) -> Option<JobId> {
        // `min_by_key` keeps the first of equal keys: arrival order.
        let gi = (0..self.guilds.len())
            .filter(|i| self.guilds[*i].owners.iter().any(|o| o.has_job(fills)))
            .min_by_key(|i| self.guilds[*i].last)?;
        let g = &mut self.guilds[gi];
        let oi = (0..g.owners.len())
            .filter(|i| g.owners[*i].has_job(fills))
            .min_by_key(|i| g.owners[*i].last)?;
        let (_, id) = g.owners[oi].jobs.pop_first()?;
        self.tick += 1;
        g.owners[oi].last = self.tick;
        g.last = self.tick;
        self.served.insert(g.guild, self.tick);
        if g.waiting() == 0 {
            self.guilds.remove(gi);
        }
        Some(id)
    }

    /// Take a waiting job out of line. `false` if it was not waiting.
    pub fn remove(&mut self, id: JobId) -> bool {
        for gi in 0..self.guilds.len() {
            for owner in &mut self.guilds[gi].owners {
                let Some(key) = owner.jobs.iter().find(|(_, v)| **v == id).map(|(k, _)| *k) else {
                    continue;
                };
                owner.jobs.remove(&key);
                if self.guilds[gi].waiting() == 0 {
                    self.guilds.remove(gi);
                }
                return true;
            }
        }
        false
    }

    /// How many jobs wait.
    #[must_use]
    pub fn len(&self) -> usize {
        self.guilds.iter().map(GuildQueue::waiting).sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.guilds.is_empty()
    }
}

/// A job in line.
struct Waiting {
    job: Job,
    seq: u64,
    submitted: Instant,
    /// Fired when a slot is granted; dropped unfired when the job is cancelled.
    grant: oneshot::Sender<()>,
    /// Handed to [`Running`] on the grant.
    cancel: oneshot::Sender<()>,
}

/// A job holding a slot.
struct Running {
    job: Job,
    seq: u64,
    submitted: Instant,
    started: Instant,
    /// Taken when the job is told to stop.
    cancel: Option<oneshot::Sender<()>>,
}

impl Running {
    fn cancelled(&self) -> bool {
        self.cancel.is_none()
    }
}

struct State {
    limit: usize,
    seq: u64,
    schedule: Schedule,
    waiting: HashMap<JobId, Waiting>,
    running: HashMap<JobId, Running>,
    recent: VecDeque<Record>,
}

impl State {
    fn submit(
        &mut self,
        id: JobId,
        job: Job,
        grant: oneshot::Sender<()>,
        cancel: oneshot::Sender<()>,
        now: Instant,
    ) {
        self.seq += 1;
        self.schedule.push(id, job.guild, job.owner, job.kind);
        self.waiting.insert(
            id,
            Waiting {
                job,
                seq: self.seq,
                submitted: now,
                grant,
                cancel,
            },
        );
        self.grant(now);
    }

    /// Hand every free slot to the next job in line.
    fn grant(&mut self, now: Instant) {
        while self.running.len() < self.limit {
            let fills = self
                .running
                .values()
                .filter(|r| r.job.kind == Kind::Fill)
                .count();
            // Half the slots, so there is always one that a song somebody waits
            // for can have soon.
            let fill = fills < (self.limit / 2).max(1);
            let Some(id) = self.schedule.pop(fill) else {
                break;
            };
            let Some(w) = self.waiting.remove(&id) else {
                continue;
            };
            crack_metrics::resolver_waited(
                w.job.kind.label(),
                now.saturating_duration_since(w.submitted),
            );
            // A receiver that is gone belongs to a dropped `run`, whose guard
            // is waiting for this lock; it finds the job running and frees it.
            let _ = w.grant.send(());
            self.running.insert(
                id,
                Running {
                    job: w.job,
                    seq: w.seq,
                    submitted: w.submitted,
                    started: now,
                    cancel: Some(w.cancel),
                },
            );
        }
        self.publish();
    }

    /// The track of `place` plays soon now: if its job still waits as a
    /// [`Kind::Fill`], it goes ahead as a [`Kind::List`]. `false`: there is no
    /// job for it, waiting or running.
    fn hurry(&mut self, place: Uuid, now: Instant) -> bool {
        let waiting = self
            .waiting
            .iter_mut()
            .find(|(_, w)| w.job.place == Some(place));
        let Some((&id, w)) = waiting else {
            return self.running.values().any(|r| r.job.place == Some(place));
        };
        if w.job.kind != Kind::Fill {
            return true;
        }
        w.job.kind = Kind::List;
        let (guild, owner) = (w.job.guild, w.job.owner);
        self.schedule.remove(id);
        self.schedule.push(id, guild, owner, Kind::List);
        self.grant(now);
        true
    }

    fn publish(&self) {
        crack_metrics::set_resolver_waiting(self.waiting.len());
        crack_metrics::set_resolver_running(self.running.len());
    }

    fn record(&mut self, record: Record) {
        if self.recent.len() == KEPT {
            self.recent.pop_front();
        }
        self.recent.push_back(record);
    }

    /// Finish a job as `outcome` (a running job that was told to stop ends
    /// `Cancelled` whatever it says), free its slot and grant it onward. A job
    /// already finished is left alone. Returns the outcome recorded, so a
    /// caller that holds a result can make it agree with the record.
    fn end(&mut self, id: JobId, outcome: Outcome, now: Instant) -> Outcome {
        let mut settled = outcome;
        if let Some(w) = self.waiting.remove(&id) {
            self.schedule.remove(id);
            self.record(Record {
                id,
                job: w.job,
                submitted: w.submitted,
                started: None,
                finished: now,
                outcome,
            });
            self.publish();
        } else if let Some(r) = self.running.remove(&id) {
            crack_metrics::resolver_ran(now.saturating_duration_since(r.started));
            if r.cancelled() {
                settled = Outcome::Cancelled;
            }
            self.record(Record {
                id,
                job: r.job,
                submitted: r.submitted,
                started: Some(r.started),
                finished: now,
                outcome: settled,
            });
            self.grant(now);
        }
        settled
    }

    fn cancel_guild(&mut self, guild: GuildId, keep: &HashSet<Uuid>, now: Instant) -> usize {
        let ours = |job: &Job| job.guild == guild && !job.place.is_some_and(|p| keep.contains(&p));
        let waiting: Vec<JobId> = self
            .waiting
            .iter()
            .filter(|(_, w)| ours(&w.job))
            .map(|(id, _)| *id)
            .collect();
        let mut count = waiting.len();
        for id in waiting {
            // Dropping the entry drops the grant sender: its `run` sees that.
            self.end(id, Outcome::Cancelled, now);
        }
        for r in self.running.values_mut().filter(|r| ours(&r.job)) {
            if let Some(cancel) = r.cancel.take() {
                let _ = cancel.send(());
                count += 1;
            }
        }
        count
    }

    fn view(&self, now: Instant) -> ResolverView {
        let mut running: Vec<(u64, JobView)> = self
            .running
            .iter()
            .map(|(id, r)| {
                (
                    r.seq,
                    JobView {
                        id: *id,
                        job: r.job.clone(),
                        waited: r.started.saturating_duration_since(r.submitted),
                        ran: Some(now.saturating_duration_since(r.started)),
                    },
                )
            })
            .collect();
        let mut waiting: Vec<(u64, JobView)> = self
            .waiting
            .iter()
            .map(|(id, w)| {
                (
                    w.seq,
                    JobView {
                        id: *id,
                        job: w.job.clone(),
                        waited: now.saturating_duration_since(w.submitted),
                        ran: None,
                    },
                )
            })
            .collect();
        running.sort_by_key(|(seq, _)| *seq);
        waiting.sort_by_key(|(seq, _)| *seq);
        ResolverView {
            limit: self.limit,
            running: running.into_iter().map(|(_, v)| v).collect(),
            waiting: waiting.into_iter().map(|(_, v)| v).collect(),
            recent: self.recent.iter().cloned().collect(),
        }
    }
}

/// The bot-wide lookup line. See the module docs.
pub struct Resolver {
    backend: Arc<dyn Backend>,
    state: Mutex<State>,
}

/// Ends its job when the `run` future goes away, however it goes: finished,
/// dropped while waiting or running, or unwound by a panic in the backend.
struct Guard<'a> {
    resolver: &'a Resolver,
    id: JobId,
    /// What to record; `Dropped` when the future never got to say.
    outcome: Option<Outcome>,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let outcome = self.outcome.unwrap_or(Outcome::Dropped);
        self.resolver.lock().end(self.id, outcome, Instant::now());
    }
}

impl Resolver {
    /// A resolver that lets `limit` lookups (at least one) run at once.
    #[must_use]
    pub fn new(limit: usize, backend: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self {
            backend,
            state: Mutex::new(State {
                limit: limit.max(1),
                seq: 0,
                schedule: Schedule::new(),
                waiting: HashMap::new(),
                running: HashMap::new(),
                recent: VecDeque::new(),
            }),
        })
    }

    /// The state. A panic while it was held cannot leave it half-changed in a
    /// way that matters more than refusing every later lookup would.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a slot, look `lookup` up, and say how it went. Dropping the
    /// returned future at any point ends the job and frees its slot.
    ///
    /// # Errors
    /// [`RunError::Cancelled`] when [`Resolver::cancel_guild`] ended the job;
    /// [`RunError::Lookup`] when the lookup failed or ran over [`LOOKUP_LIMIT`]
    /// (`LookupError::TimedOut`).
    pub async fn run(&self, job: Job, lookup: Lookup) -> Result<Found, RunError> {
        let id = JobId::fresh();
        let (grant_tx, grant_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let mut guard = Guard {
            resolver: self,
            id,
            outcome: None,
        };
        self.lock()
            .submit(id, job, grant_tx, cancel_tx, Instant::now());
        if grant_rx.await.is_err() {
            guard.outcome = Some(Outcome::Cancelled);
            return Err(RunError::Cancelled);
        }
        // The cancel sender lives in `Running` and is only ever fired, never
        // dropped, while the job runs; a closed channel is not a cancel.
        let ran = tokio::select! {
            r = tokio::time::timeout(
                LOOKUP_LIMIT,
                // A panic inside the lookup (a library `unwrap`) must come back
                // as an error the command can report, not unwind through it and
                // leave its reply on "loading…".
                std::panic::AssertUnwindSafe(self.backend.resolve(lookup)).catch_unwind(),
            ) => Some(r),
            Ok(()) = cancel_rx => None,
        };
        let (outcome, result) = match ran {
            None => (Outcome::Cancelled, Err(RunError::Cancelled)),
            Some(Err(_elapsed)) => (
                Outcome::TimedOut,
                Err(RunError::Lookup(LookupError::TimedOut)),
            ),
            Some(Ok(Err(_panic))) => {
                tracing::error!("lookup {id:?} panicked; reported as a failed lookup");
                (
                    Outcome::NotFound,
                    Err(RunError::Lookup(LookupError::Failed(CrackedError::Other(
                        LOOKUP_CRASHED,
                    )))),
                )
            },
            Some(Ok(Ok(Ok(found)))) => (Outcome::Found, Ok(found)),
            Some(Ok(Ok(Err(LookupError::TimedOut)))) => (
                Outcome::TimedOut,
                Err(RunError::Lookup(LookupError::TimedOut)),
            ),
            Some(Ok(Ok(Err(e)))) => (Outcome::NotFound, Err(RunError::Lookup(e))),
        };
        // Settle once, under the lock: whether a cancel came first is decided
        // here, so what is returned and what is recorded always agree.
        let settled = self.lock().end(id, outcome, Instant::now());
        guard.outcome = Some(settled);
        if settled == Outcome::Cancelled && outcome != Outcome::Cancelled {
            return Err(RunError::Cancelled);
        }
        result
    }

    /// End `guild`'s jobs: those waiting at once, those running by telling
    /// them to stop (their `run` returns [`RunError::Cancelled`] and their slot
    /// is freed then). How many jobs were told.
    pub fn cancel_guild(&self, guild: GuildId) -> usize {
        self.cancel_guild_except(guild, &HashSet::new())
    }

    /// [`Self::cancel_guild`], but the lookups for the places in `keep` go on.
    pub fn cancel_guild_except(&self, guild: GuildId, keep: &HashSet<Uuid>) -> usize {
        self.lock().cancel_guild(guild, keep, Instant::now())
    }

    /// The track of `place` plays soon now, so its lookup must not wait as the
    /// rest of its list does. Nothing changes if it is not waiting as a fill.
    ///
    /// `false`: no lookup for `place` is waiting or running. One whose
    /// [`run`](Self::run) has not been polled yet is not known here: ask again.
    pub fn hurry(&self, place: Uuid) -> bool {
        self.lock().hurry(place, Instant::now())
    }

    /// How many lookups may run at once.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.lock().limit
    }

    #[must_use]
    pub fn snapshot(&self) -> ResolverView {
        self.lock().view(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::music::lookup::ScriptedBackend;
    use crack_types::QueryType;
    use serenity::all::UserId;
    use tokio::task::JoinHandle;

    const A: GuildId = GuildId::new(1);
    const B: GuildId = GuildId::new(2);
    const U1: Requester = Requester::User(UserId::new(10));
    const U2: Requester = Requester::User(UserId::new(20));

    fn id() -> JobId {
        JobId::fresh()
    }

    fn drain(s: &mut Schedule) -> Vec<JobId> {
        std::iter::from_fn(|| s.pop(true)).collect()
    }

    #[test]
    fn two_guilds_alternate() {
        let mut s = Schedule::new();
        let (a1, a2, a3, b1, b2) = (id(), id(), id(), id(), id());
        for (j, g) in [(a1, A), (a2, A), (a3, A), (b1, B), (b2, B)] {
            s.push(j, g, U1, Kind::List);
        }
        assert_eq!(drain(&mut s), [a1, b1, a2, b2, a3]);
        assert!(s.is_empty());
    }

    #[test]
    fn two_owners_in_a_guild_alternate() {
        let mut s = Schedule::new();
        let (x1, x2, y1, y2) = (id(), id(), id(), id());
        for (j, o) in [(x1, U1), (x2, U1), (y1, U2), (y2, U2)] {
            s.push(j, A, o, Kind::List);
        }
        assert_eq!(drain(&mut s), [x1, y1, x2, y2]);
    }

    #[test]
    fn an_owners_single_goes_before_their_list_jobs() {
        let mut s = Schedule::new();
        let (l1, l2, single) = (id(), id(), id());
        s.push(l1, A, U1, Kind::List);
        s.push(l2, A, U1, Kind::List);
        s.push(single, A, U1, Kind::Single);
        assert_eq!(drain(&mut s), [single, l1, l2]);
    }

    #[test]
    fn a_single_does_not_jump_another_owners_turn() {
        let mut s = Schedule::new();
        let (x1, y1, ysingle) = (id(), id(), id());
        s.push(x1, A, U1, Kind::List);
        s.push(y1, A, U2, Kind::List);
        s.push(ysingle, A, U2, Kind::Single);
        // U1 is first in the ring; U2's single comes before U2's list.
        assert_eq!(drain(&mut s), [x1, ysingle, y1]);
    }

    #[test]
    fn submission_order_holds_within_a_kind() {
        let mut s = Schedule::new();
        let ids: Vec<JobId> = (0..4).map(|_| id()).collect();
        for j in &ids {
            s.push(*j, A, U1, Kind::Single);
        }
        assert_eq!(drain(&mut s), ids);
    }

    #[test]
    fn removing_a_waiting_job_takes_it_out_and_tidies_the_rings() {
        let mut s = Schedule::new();
        let (a1, a2, b1) = (id(), id(), id());
        s.push(a1, A, U1, Kind::List);
        s.push(a2, A, U1, Kind::List);
        s.push(b1, B, U1, Kind::List);
        assert!(s.remove(a1));
        assert!(!s.remove(a1), "already gone");
        assert!(s.remove(b1), "B's only job: B leaves the ring");
        assert_eq!(s.len(), 1);
        assert_eq!(drain(&mut s), [a2]);
        assert!(!s.remove(a2));
    }

    #[test]
    fn a_newcomer_goes_before_a_server_that_just_started_a_job() {
        let mut s = Schedule::new();
        let a: Vec<JobId> = (0..4).map(|_| id()).collect();
        for j in &a {
            s.push(*j, A, U1, Kind::List);
        }
        assert_eq!(s.pop(true), Some(a[0]));
        let b1 = id();
        s.push(b1, B, U2, Kind::Single);
        assert_eq!(s.pop(true), Some(b1), "B had no turn yet");
        assert_eq!(s.pop(true), Some(a[1]));
    }

    #[test]
    fn a_server_that_empties_and_returns_does_not_jump_the_line() {
        let mut s = Schedule::new();
        let (a1, a2, b1, b2) = (id(), id(), id(), id());
        s.push(a1, A, U1, Kind::List);
        s.push(b1, B, U2, Kind::List);
        s.push(b2, B, U2, Kind::List);
        assert_eq!(s.pop(true), Some(a1));
        assert_eq!(s.pop(true), Some(b1));
        // A returns: it was served before B's last turn, so it goes first now,
        // and then B, not A twice.
        s.push(a2, A, U1, Kind::List);
        assert_eq!(drain(&mut s), [a2, b2]);
    }

    #[test]
    fn a_fill_waits_for_every_other_job_anywhere() {
        let mut s = Schedule::new();
        let (f1, f2, single, near) = (id(), id(), id(), id());
        s.push(f1, A, U1, Kind::Fill);
        s.push(f2, A, U1, Kind::Fill);
        s.push(near, A, U1, Kind::List);
        s.push(single, B, U2, Kind::Single);
        assert_eq!(drain(&mut s), [near, single, f1, f2]);
        assert!(s.is_empty());

        s.push(f1, A, U1, Kind::Fill);
        assert_eq!(s.pop(false), None, "no slot for a fill");
        assert_eq!(s.len(), 1);
        s.push(single, B, U2, Kind::Single);
        assert_eq!(s.pop(false), Some(single));
        assert_eq!(s.pop(true), Some(f1));
    }

    #[test]
    fn servers_and_people_take_turns_at_filling_too() {
        let mut s = Schedule::new();
        let (a1, a2, b1, c1) = (id(), id(), id(), id());
        s.push(a1, A, U1, Kind::Fill);
        s.push(a2, A, U1, Kind::Fill);
        s.push(c1, A, U2, Kind::Fill);
        s.push(b1, B, U2, Kind::Fill);
        assert_eq!(drain(&mut s), [a1, b1, c1, a2]);
    }

    fn job(guild: GuildId, owner: Requester, kind: Kind, label: &str) -> Job {
        Job {
            guild,
            owner,
            kind,
            block: None,
            place: None,
            label: label.to_owned(),
        }
    }

    fn lookup(label: &str) -> Lookup {
        Lookup {
            query: QueryType::Keywords(label.to_owned()),
            starts_now: false,
        }
    }

    type Run = JoinHandle<Result<Found, RunError>>;

    fn go(r: &Arc<Resolver>, guild: GuildId, owner: Requester, kind: Kind, label: &str) -> Run {
        let r = r.clone();
        let (j, l) = (job(guild, owner, kind, label), lookup(label));
        tokio::spawn(async move { r.run(j, l).await })
    }

    fn list(r: &Arc<Resolver>, label: &str) -> Run {
        go(r, A, U1, Kind::List, label)
    }

    /// Let every task run until all are idle, moving the paused clock `by`.
    async fn pass(by: Duration) {
        tokio::time::sleep(by).await;
    }

    const SEC: Duration = Duration::from_secs(1);

    fn resolver(limit: usize, backend: ScriptedBackend) -> (Arc<Resolver>, Arc<ScriptedBackend>) {
        let backend = Arc::new(backend);
        (Resolver::new(limit, backend.clone()), backend)
    }

    #[tokio::test(start_paused = true)]
    async fn never_more_than_the_limit_runs() {
        let mut scripted = ScriptedBackend::new();
        for n in 0..5 {
            scripted = scripted.delay(&format!("j{n}"), 10 * SEC);
        }
        let (r, backend) = resolver(2, scripted);
        let runs: Vec<Run> = (0..5).map(|n| list(&r, &format!("j{n}"))).collect();
        pass(SEC).await;
        assert_eq!(backend.asked().len(), 2);
        let v = r.snapshot();
        assert_eq!((v.running.len(), v.waiting.len(), v.limit), (2, 3, 2));
        let mut peak = 0;
        for _ in 0..4 {
            pass(10 * SEC).await;
            peak = peak.max(r.snapshot().running.len());
        }
        assert!(peak <= 2);
        for run in runs {
            assert!(run.await.unwrap().is_ok());
        }
        assert_eq!(backend.asked().len(), 5);
        let v = r.snapshot();
        assert_eq!(
            (v.running.len(), v.waiting.len(), v.recent.len()),
            (0, 0, 5)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fills_hold_at_most_half_the_slots() {
        let mut scripted = ScriptedBackend::new();
        for n in 0..6 {
            scripted = scripted.delay(&format!("f{n}"), 10 * SEC);
        }
        let (r, backend) = resolver(4, scripted.delay("play", 10 * SEC));
        let _fills: Vec<Run> = (0..6)
            .map(|n| go(&r, A, U1, Kind::Fill, &format!("f{n}")))
            .collect();
        pass(SEC).await;
        assert_eq!(backend.asked(), ["f0", "f1"]);
        // So a play elsewhere starts at once.
        let _play = go(&r, B, U2, Kind::Single, "play");
        pass(SEC).await;
        assert_eq!(backend.asked(), ["f0", "f1", "play"]);
        // With one slot in all, a fill may still have it.
        let (r, backend) = resolver(1, ScriptedBackend::new());
        go(&r, A, U1, Kind::Fill, "f").await.unwrap().unwrap();
        assert_eq!(backend.asked(), ["f"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hurried_fill_goes_ahead_of_the_others() {
        let (r, backend) = resolver(1, ScriptedBackend::new().delay("busy", 10 * SEC));
        let _busy = go(&r, B, U2, Kind::Single, "busy");
        pass(SEC).await;
        let place = Uuid::new_v4();
        let fill = |label: &str, place| {
            let (r, l) = (r.clone(), lookup(label));
            let j = Job {
                place,
                ..job(A, U1, Kind::Fill, label)
            };
            tokio::spawn(async move { r.run(j, l).await })
        };
        let _first = fill("first", None);
        let _wanted = fill("wanted", Some(place));
        pass(SEC).await;
        assert!(r.hurry(place));
        // Asking twice, or for a place nobody looks up, changes nothing.
        assert!(r.hurry(place));
        assert!(!r.hurry(Uuid::new_v4()));
        assert_eq!(r.snapshot().waiting.len(), 2);
        pass(20 * SEC).await;
        assert_eq!(backend.asked(), ["busy", "wanted", "first"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_single_play_elsewhere_gets_the_next_free_slot() {
        let mut scripted = ScriptedBackend::new().delay("a0", 10 * SEC);
        for n in 1..=10 {
            scripted = scripted.delay(&format!("a{n}"), 10 * SEC);
        }
        let (r, backend) = resolver(1, scripted);
        let _a: Vec<Run> = (0..=10).map(|n| list(&r, &format!("a{n}"))).collect();
        pass(SEC).await;
        let b = go(&r, B, U2, Kind::Single, "b");
        pass(SEC).await;
        assert_eq!(backend.asked(), ["a0"]);
        pass(10 * SEC).await;
        assert_eq!(
            backend.asked()[..2],
            ["a0", "b"],
            "B's play is next, not a1"
        );
        assert!(b.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_run_frees_its_slot() {
        let (r, backend) = resolver(
            2,
            ScriptedBackend::new()
                .hanging("r1")
                .hanging("r2")
                .hanging("w3"),
        );
        let r1 = list(&r, "r1");
        let r2 = list(&r, "r2");
        let w3 = list(&r, "w3");
        pass(SEC).await;
        assert_eq!(backend.asked(), ["r1", "r2"]);
        assert_eq!(r.snapshot().waiting.len(), 1);

        w3.abort();
        pass(SEC).await;
        let v = r.snapshot();
        assert_eq!((v.running.len(), v.waiting.len()), (2, 0));
        assert_eq!(v.recent.last().unwrap().outcome, Outcome::Dropped);
        assert_eq!(v.recent.last().unwrap().started, None);

        r1.abort();
        r2.abort();
        pass(SEC).await;
        let v = r.snapshot();
        assert_eq!((v.running.len(), v.waiting.len()), (0, 0));
        assert!(v.recent.iter().all(|x| x.outcome == Outcome::Dropped));

        let n1 = list(&r, "n1");
        let n2 = list(&r, "n2");
        pass(SEC).await;
        assert_eq!(backend.asked(), ["r1", "r2", "n1", "n2"]);
        assert!(n1.await.unwrap().is_ok());
        assert!(n2.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_over_a_minute_is_timed_out_and_frees_its_slot() {
        let (r, backend) = resolver(1, ScriptedBackend::new().hanging("stuck"));
        let stuck = list(&r, "stuck");
        let next = list(&r, "next");
        pass(59 * SEC).await;
        assert_eq!(backend.asked(), ["stuck"]);
        pass(2 * SEC).await;
        assert!(matches!(
            stuck.await.unwrap(),
            Err(RunError::Lookup(LookupError::TimedOut))
        ));
        assert!(next.await.unwrap().is_ok());
        let recent = r.snapshot().recent;
        assert_eq!(recent[0].outcome, Outcome::TimedOut);
        assert_eq!(
            recent[0].finished - recent[0].started.unwrap(),
            LOOKUP_LIMIT
        );
        assert_eq!(recent[1].outcome, Outcome::Found);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_not_found_and_a_backend_timeout_is_timed_out() {
        let (r, _) = resolver(1, ScriptedBackend::new().failing("bad"));
        let bad = list(&r, "bad").await.unwrap();
        assert!(matches!(bad, Err(RunError::Lookup(LookupError::Failed(_)))));
        assert_eq!(r.snapshot().recent[0].outcome, Outcome::NotFound);

        struct Slow;
        #[serenity::async_trait]
        impl Backend for Slow {
            async fn resolve(&self, _: Lookup) -> Result<Found, LookupError> {
                Err(LookupError::TimedOut)
            }
        }
        let r = Resolver::new(1, Arc::new(Slow));
        let out = r.run(job(A, U1, Kind::Single, "x"), lookup("x")).await;
        assert!(matches!(out, Err(RunError::Lookup(LookupError::TimedOut))));
        assert_eq!(r.snapshot().recent[0].outcome, Outcome::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_guild_ends_waiting_and_running_jobs_and_leaves_other_guilds() {
        let (r, backend) = resolver(
            2,
            ScriptedBackend::new()
                .hanging("a-run")
                .delay("b-run", 10 * SEC),
        );
        let a_run = go(&r, A, U1, Kind::Single, "a-run");
        let b_run = go(&r, B, U2, Kind::Single, "b-run");
        let a_wait = go(&r, A, U1, Kind::List, "a-wait");
        let b_wait = go(&r, B, U2, Kind::List, "b-wait");
        pass(SEC).await;
        assert_eq!(backend.asked(), ["a-run", "b-run"]);

        assert_eq!(r.cancel_guild(A), 2);
        assert_eq!(r.cancel_guild(A), 0, "nothing of A's is left to tell");
        pass(SEC).await;
        assert!(matches!(a_run.await.unwrap(), Err(RunError::Cancelled)));
        assert!(matches!(a_wait.await.unwrap(), Err(RunError::Cancelled)));
        // A's slot went to B's waiting job, not to A's cancelled one.
        assert_eq!(backend.asked(), ["a-run", "b-run", "b-wait"]);

        pass(10 * SEC).await;
        assert!(b_run.await.unwrap().is_ok());
        assert!(b_wait.await.unwrap().is_ok());
        let v = r.snapshot();
        assert_eq!((v.running.len(), v.waiting.len()), (0, 0));
        let cancelled: Vec<&str> = v
            .recent
            .iter()
            .filter(|x| x.outcome == Outcome::Cancelled)
            .map(|x| x.job.label.as_str())
            .collect();
        assert_eq!(cancelled.len(), 2);
        assert!(cancelled.contains(&"a-run") && cancelled.contains(&"a-wait"));
        assert!(v
            .recent
            .iter()
            .filter(|x| x.job.guild == B)
            .all(|x| x.outcome == Outcome::Found));
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_lookup_frees_its_slot() {
        struct Boom(ScriptedBackend);
        #[serenity::async_trait]
        impl Backend for Boom {
            async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError> {
                if matches!(&lookup.query, QueryType::Keywords(k) if k == "boom") {
                    panic!("the backend panicked");
                }
                self.0.resolve(lookup).await
            }
        }
        let r = Resolver::new(1, Arc::new(Boom(ScriptedBackend::new())));
        let boom = go(&r, A, U1, Kind::List, "boom");
        let after = go(&r, A, U1, Kind::List, "after");
        pass(SEC).await;
        assert!(matches!(
            boom.await.unwrap(),
            Err(RunError::Lookup(LookupError::Failed(CrackedError::Other(
                LOOKUP_CRASHED
            ))))
        ));
        assert!(after.await.unwrap().is_ok(), "the next job got the slot");
        let v = r.snapshot();
        assert_eq!((v.running.len(), v.waiting.len()), (0, 0));
        assert_eq!(v.recent[0].outcome, Outcome::NotFound);
        // And the limit did not shrink: one job runs, as before.
        let again = go(&r, A, U1, Kind::List, "again");
        assert!(again.await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn records_are_capped_at_500_and_carry_timings() {
        let (r, _) = resolver(
            1,
            ScriptedBackend::new()
                .delay("slow", 5 * SEC)
                .failing("missing"),
        );
        let slow = list(&r, "slow");
        let queued = go(&r, B, U2, Kind::Single, "queued");
        pass(SEC).await;
        slow.await.unwrap().unwrap();
        queued.await.unwrap().unwrap();
        let v = r.snapshot();
        let (s, q) = (&v.recent[0], &v.recent[1]);
        assert_eq!(s.job.label, "slow");
        assert_eq!(s.started.unwrap() - s.submitted, Duration::ZERO);
        assert_eq!(s.finished - s.started.unwrap(), 5 * SEC);
        assert_eq!(q.job.label, "queued");
        assert_eq!(q.started.unwrap() - q.submitted, 5 * SEC, "it waited");
        assert_eq!(q.finished, q.started.unwrap());

        for n in 0..510 {
            let label = if n % 2 == 0 { "missing" } else { "ok" };
            let _ = go(&r, A, U1, Kind::List, label).await;
        }
        let v = r.snapshot();
        assert_eq!(v.recent.len(), KEPT);
        assert!(
            v.recent.iter().all(|x| x.job.label != "slow"),
            "the oldest fell off"
        );
        assert!(v.recent.windows(2).all(|w| w[0].finished <= w[1].finished));
        assert_eq!(v.recent[0].outcome, Outcome::NotFound);
        assert_eq!(v.recent[1].outcome, Outcome::Found);
    }

    #[tokio::test(start_paused = true)]
    async fn snapshot_lists_running_and_waiting_with_ages() {
        let (r, _) = resolver(
            1,
            ScriptedBackend::new()
                .delay("a", 10 * SEC)
                .delay("b", SEC)
                .delay("c", SEC),
        );
        let _a = go(&r, A, U1, Kind::List, "a");
        pass(SEC).await;
        let _b = go(&r, A, U1, Kind::List, "b");
        let _c = go(&r, B, U2, Kind::Single, "c");
        pass(2 * SEC).await;
        let v = r.snapshot();
        assert_eq!(v.limit, 1);
        assert!(v.recent.is_empty());
        assert_eq!(v.running.len(), 1);
        assert_eq!(v.running[0].job.label, "a");
        assert_eq!(v.running[0].waited, Duration::ZERO);
        assert_eq!(v.running[0].ran, Some(3 * SEC));
        let waiting: Vec<(&str, Duration, Option<Duration>)> = v
            .waiting
            .iter()
            .map(|w| (w.job.label.as_str(), w.waited, w.ran))
            .collect();
        assert_eq!(waiting, [("b", 2 * SEC, None), ("c", 2 * SEC, None)]);
        assert_eq!(v.waiting[0].job.owner, U1);
    }

    /// A backend that cancels its own guild just before it answers: the
    /// cancel lands after the answer exists and before `run` has settled.
    struct CancelsThenAnswers {
        resolver: std::sync::OnceLock<Arc<Resolver>>,
        answer: fn() -> Result<Found, LookupError>,
    }

    #[serenity::async_trait]
    impl Backend for CancelsThenAnswers {
        async fn resolve(&self, _: Lookup) -> Result<Found, LookupError> {
            let told = self.resolver.get().unwrap().cancel_guild(A);
            assert_eq!(told, 1, "the running job is told");
            (self.answer)()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_cancelled_before_run_returns_is_cancelled_to_its_caller_too() {
        let answers: [fn() -> Result<Found, LookupError>; 3] = [
            || {
                Ok(Found {
                    source: crate::music::player::PlaySource::url("https://example.invalid/x"),
                    metadata: None,
                    via: crate::music::lookup::Via::Link,
                })
            },
            || Err(LookupError::TimedOut),
            || Err(LookupError::Failed(CrackedError::Other("no luck"))),
        ];
        for answer in answers {
            let backend = Arc::new(CancelsThenAnswers {
                resolver: std::sync::OnceLock::new(),
                answer,
            });
            let r = Resolver::new(1, backend.clone());
            backend.resolver.set(r.clone()).ok().unwrap();
            let out = r.run(job(A, U1, Kind::Single, "x"), lookup("x")).await;
            assert!(matches!(out, Err(RunError::Cancelled)), "{out:?}");
            let v = r.snapshot();
            assert_eq!(v.recent.len(), 1);
            assert_eq!(v.recent[0].outcome, Outcome::Cancelled);
            assert_eq!(v.running.len(), 0);
        }
    }
}
