//! The one owner of the voice connection.
//!
//! songbird hands out `Arc<Mutex<Call>>`, and the bot used to pass that around
//! everywhere. [`Voices`] and [`Voice`] are the only names for it that the rest
//! of the bot needs: reads (`state`, `channel`), handler registration, and the
//! driver for the songbird player. Nothing here returns a lock guard or a
//! `Call`, and the call's lock is taken only inside this module: by
//! [`Voice::with`], by [`Voices::snapshot`] and by the join helper. It is a
//! leaf lock: nothing awaits, and no other lock is taken, while it is held
//! (except songbird's own `join`, `deafen` and `leave`).
//!
//! This is the only module that names songbird's `Call` and `Songbird`.
//! `clippy.toml` bans both types and the methods that hand out a call; this
//! module carries the one `#![expect]` for it.
#![expect(
    clippy::disallowed_types,
    reason = "the voice owner: the one module that names songbird's Call and manager"
)]

use serenity::{
    all::{ChannelId, GuildId},
    async_trait,
    gateway::VoiceGatewayManager,
};
use songbird::{driver::Driver, error::JoinError, Call, Event, EventHandler, Songbird};
use std::sync::Arc;
use tokio::sync::Mutex;

#[cfg(any(test, feature = "test-support"))]
use serenity::all::UserId;

mod join;
mod leave;

pub use join::join_permitted;
pub use leave::disconnect;

/// What the voice connection of one guild is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    /// songbird holds no call for this guild.
    Absent,
    /// A call is registered with no complete connection (a join that only
    /// started, or failed). The channel is the one it was joining, if any.
    Unconnected(Option<ChannelId>),
    Connected(ChannelId),
}

/// Where the calls live.
#[derive(Clone)]
enum Backing {
    Manager(Arc<Songbird>),
    /// Tests: one standalone call answers for every guild. It has no
    /// connection to read, so the channel it reports is given.
    #[cfg(any(test, feature = "test-support"))]
    Offline {
        call: Arc<Mutex<Call>>,
        channel: Arc<std::sync::Mutex<Option<ChannelId>>>,
    },
}

/// Every guild's voice connection.
#[derive(Clone)]
pub struct Voices {
    backing: Backing,
    /// Guilds whose voice session is lent to another player (Lavalink): the
    /// call stays registered and joined, but its driver is disconnected.
    lent: Arc<dashmap::DashSet<GuildId>>,
    /// One join at a time per guild; see [`Voice::join_turn`].
    joining: Arc<dashmap::DashMap<GuildId, Arc<Mutex<()>>>>,
}

/// One guild's Discord voice session, as another player needs it to connect
/// in songbird's place. The token is a secret: `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq)]
pub struct VoiceSession {
    pub endpoint: String,
    pub session_id: String,
    pub token: String,
    pub channel: ChannelId,
}

impl std::fmt::Debug for VoiceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceSession")
            .field("endpoint", &self.endpoint)
            .field("session_id", &self.session_id)
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// How long [`Voice::reclaim_session`] waits for songbird to reconnect.
const RECLAIM_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// One guild's voice connection. Never a `Call`.
#[derive(Clone)]
pub struct Voice {
    voices: Voices,
    guild: GuildId,
}

impl std::fmt::Debug for Voice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Voice")
            .field("guild", &self.guild)
            .finish_non_exhaustive()
    }
}

/// A complete connection is exactly what the old `connected_call` tested:
/// connection info AND a channel.
fn state_of(call: &Call) -> VoiceState {
    let channel = call.current_channel().map(|c| ChannelId::new(c.get()));
    match (call.current_connection().is_some(), channel) {
        (true, Some(channel)) => VoiceState::Connected(channel),
        (_, channel) => VoiceState::Unconnected(channel),
    }
}

impl Voices {
    #[must_use]
    pub fn new(config: songbird::Config) -> Self {
        Self {
            backing: Backing::Manager(Songbird::serenity_from_config(config)),
            lent: Arc::default(),
            joining: Arc::default(),
        }
    }

    /// One guild's voice connection.
    #[must_use]
    pub fn of(&self, guild: GuildId) -> Voice {
        Voice {
            voices: self.clone(),
            guild,
        }
    }

    /// Every guild songbird holds a call for, one lock per call, no lock kept.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place that lists every call songbird holds, to report each guild's state; it keeps no call and no lock"
    )]
    pub async fn snapshot(&self) -> Vec<(GuildId, VoiceState)> {
        match &self.backing {
            Backing::Manager(manager) => {
                // Collect first: the manager's iterator must not live across
                // an await.
                let calls: Vec<_> = manager
                    .iter()
                    .map(|(guild, call)| (GuildId::new(guild.get()), call))
                    .collect();
                let mut out = Vec::with_capacity(calls.len());
                for (guild, call) in calls {
                    out.push((guild, state_of(&*call.lock().await)));
                }
                out
            },
            #[cfg(any(test, feature = "test-support"))]
            Backing::Offline { .. } => {
                // The offline call answers for every guild, so there is no
                // list of them: report the one guild the test fixtures use.
                vec![(
                    crate::music::ops::test_support::GUILD,
                    self.offline_channel_state(),
                )]
            },
        }
    }

    /// Whether `other` is this same connection owner: the same songbird
    /// manager (or, offline, the same call). Never true across variants.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn same_manager(&self, other: &Voices) -> bool {
        match (&self.backing, &other.backing) {
            (Backing::Manager(a), Backing::Manager(b)) => Arc::ptr_eq(a, b),
            (Backing::Offline { call: a, .. }, Backing::Offline { call: b, .. }) => {
                Arc::ptr_eq(a, b)
            },
            _ => false,
        }
    }

    /// What serenity's `.voice_manager(..)` takes: the gateway side of the
    /// manager, as a trait object, so that the registration site names no
    /// songbird type.
    ///
    /// # Panics
    /// On the offline test variant, which has no manager.
    #[must_use]
    pub fn gateway(&self) -> Arc<dyn VoiceGatewayManager> {
        match &self.backing {
            Backing::Manager(manager) => manager.clone(),
            #[cfg(any(test, feature = "test-support"))]
            Backing::Offline { .. } => panic!("an offline Voices has no songbird manager"),
        }
    }

    /// One standalone call answers for every guild; it reports no channel.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn offline() -> Self {
        Self::offline_with(None)
    }

    /// Like [`Voices::offline`], but it reports `Connected(channel)`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn offline_in(channel: ChannelId) -> Self {
        Self::offline_with(Some(channel))
    }

    /// Tests: the offline connection is now in `channel`, or in none.
    #[cfg(any(test, feature = "test-support"))]
    pub fn move_offline(&self, channel: Option<ChannelId>) {
        if let Backing::Offline { channel: now, .. } = &self.backing {
            *now.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = channel;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn offline_channel_state(&self) -> VoiceState {
        match &self.backing {
            Backing::Offline { channel, .. } => offline_state(
                *channel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ),
            Backing::Manager(_) => VoiceState::Absent,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn offline_with(channel: Option<ChannelId>) -> Self {
        // 🪤 `standalone_call` creates songbird's scheduler on a runtime that
        // outlives the test; see `lasting_scheduler`.
        let call = standalone_call(crate::music::ops::test_support::GUILD, UserId::new(2));
        Self {
            backing: Backing::Offline {
                call: Arc::new(Mutex::new(call)),
                channel: Arc::new(std::sync::Mutex::new(channel)),
            },
            lent: Arc::default(),
            joining: Arc::default(),
        }
    }

    /// Register a call for `guild` with no connection (songbird's
    /// `get_or_insert`). Manager-backed only; the offline variant already
    /// answers for every guild, so there it does nothing.
    #[cfg(any(test, feature = "test-support"))]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: registers an unconnected call so tests can exercise a manager that holds one, and returns none"
    )]
    pub fn register(&self, guild: GuildId) {
        let Backing::Manager(manager) = &self.backing else {
            return;
        };
        lasting_scheduler();
        // `get_or_insert` needs the manager initialised; a second call is a
        // no-op, so every registration may do it.
        manager.initialise_client_data(1, UserId::new(2));
        let _registered = manager.get_or_insert(guild);
    }
}

#[cfg(any(test, feature = "test-support"))]
fn offline_state(channel: Option<ChannelId>) -> VoiceState {
    channel.map_or(VoiceState::Unconnected(None), VoiceState::Connected)
}

/// Create songbird's process-wide mixer scheduler on a runtime that outlives
/// every test. Call it before building any `Call`.
///
/// 🪤 songbird keeps one process-wide mixer scheduler, and the task behind it
/// is `tokio::spawn`ed onto whichever runtime first builds a call. Every
/// `#[tokio::test]` has its own runtime, so when the test that happened to
/// create the scheduler finished, the scheduler died with it, and the next
/// test to build a call panicked in `Scheduler::new_mixer` with `SendError`.
/// Which test that was depended on ordering: it failed CI once on ct#586 and
/// every time under `--test-threads=1`. The scheduler is now created first,
/// on a runtime that lives as long as the test process.
#[cfg(any(test, feature = "test-support"))]
fn lasting_scheduler() {
    let _inside = lasting_runtime().enter();
    songbird::driver::get_default_scheduler();
}

/// The runtime that lives as long as the test process.
#[cfg(any(test, feature = "test-support"))]
fn lasting_runtime() -> &'static tokio::runtime::Runtime {
    static LASTING: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    LASTING.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("songbird-test-scheduler")
            .enable_all()
            .build()
            .expect("a runtime for songbird's test scheduler")
    })
}

/// A `Call::standalone` that cannot be orphaned by another test: it creates
/// the scheduler first, see [`lasting_scheduler`] for the trap.
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::disallowed_methods,
    reason = "the one sanctioned test constructor; see lasting_scheduler"
)]
fn standalone_call(guild: GuildId, user: UserId) -> Call {
    lasting_scheduler();
    // A plain `#[test]` (no runtime of its own) still builds a call: songbird
    // spawns the call's driver task, so give it the lasting runtime.
    let _inside = tokio::runtime::Handle::try_current()
        .is_err()
        .then(|| lasting_runtime().enter());
    Call::standalone(guild, user)
}

impl Voice {
    #[must_use]
    pub fn guild(&self) -> GuildId {
        self.guild
    }

    /// The call, if one is registered. Private: the only way to name it.
    fn call(&self) -> Option<Arc<Mutex<Call>>> {
        match &self.voices.backing {
            Backing::Manager(manager) =>
            {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "the owner: it is the one place that asks whether songbird holds a call, and `state` turns the answer into the right question"
                )]
                manager.get(self.guild)
            },
            #[cfg(any(test, feature = "test-support"))]
            Backing::Offline { call, .. } => Some(call.clone()),
        }
    }

    /// The call, registering one if songbird holds none. Private, and for the
    /// join alone: a join creates the call it joins with.
    #[expect(
        clippy::disallowed_methods,
        reason = "a join creates the call it joins with; private to this module, so no caller outside can obtain a call from it"
    )]
    fn call_or_register(&self) -> Arc<Mutex<Call>> {
        match &self.voices.backing {
            Backing::Manager(manager) => manager.get_or_insert(self.guild),
            #[cfg(any(test, feature = "test-support"))]
            Backing::Offline { call, .. } => call.clone(),
        }
    }

    /// This guild's turn to join, held until the join has ended and a failed one
    /// has been cleaned up. songbird starts a join that overlaps another by
    /// leaving, and that leave ends the call for both.
    ///
    /// Not the call's lock: that one must stay free while the gateway answers.
    async fn join_turn(&self) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = self.voices.joining.entry(self.guild).or_default().clone();
        turn.lock_owned().await
    }

    /// songbird's two join stages, run by hand so the bot can deafen in between.
    /// Mirrors `Songbird::join_inner`.
    ///
    /// Two constraints:
    /// - **Never deafen before stage 1.** `Call::deafen` sends a voice-state update
    ///   for the `Call`'s connected channel, which on a fresh `Call` is `None`, and
    ///   Discord reads `channel_id: null` as "leave voice". That would run the
    ///   disconnect cleanup in the middle of a join (e.g. the `/gp` resume rejoin).
    /// - **Release the `Call` lock before awaiting stage 2.** The gateway events that
    ///   complete the join need that lock.
    ///
    /// A failed `deafen` is logged and the join carries on; an undeafened bot is no
    /// worse than before.
    ///
    /// Call it only from `join_permitted`, which takes the `JoinPermit`; anything
    /// else would be a join without the permission gate.
    ///
    /// 🔑 This cannot use [`Voice::with`]: stage 1 awaits songbird's own `join`
    /// and `deafen` with the lock held, which a sync closure cannot do. It is
    /// the one place (with the raw leave) that holds the call across an await.
    async fn join_deafened(&self, channel_id: ChannelId) -> Result<(), JoinError> {
        let guild_id = self.guild;
        let call = self.call_or_register();
        let stage_1 = {
            let mut handler = call.lock().await;
            // The one permitted `Call::join` in the crate -- `clippy.toml` bans it
            // (and `Songbird::join`) everywhere else, which is what makes
            // `join_permitted` the only door rather than merely the recommended
            // one.
            #[expect(
                clippy::disallowed_methods,
                reason = "the one sanctioned join; see join_permitted"
            )]
            let joining = handler.join(channel_id).await;
            if joining.is_ok() && !handler.is_deaf() {
                if let Err(e) = handler.deafen(true).await {
                    tracing::warn!("Could not self-deafen in {channel_id:?} ({guild_id:?}): {e:?}");
                }
            }
            joining
        };
        match stage_1 {
            Ok(join) => join.await,
            Err(e) => Err(e),
        }
    }

    /// songbird's own leave-then-forget (`Songbird::remove`), and the channel
    /// the call was registered for when it ran, connected or not (`None` if
    /// it had none). `NoCall` if no call is registered.
    ///
    /// Raw `get` on purpose, not [`Voice::channel`]: what is registered is what
    /// `remove` will discard, connected or not. Read it first; `remove` drops
    /// the Call.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one audited caller of `Songbird::remove`; see clippy.toml"
    )]
    async fn leave(&self) -> Result<Option<ChannelId>, JoinError> {
        let channel = match self.state().await {
            VoiceState::Connected(channel) | VoiceState::Unconnected(Some(channel)) => {
                Some(channel)
            },
            VoiceState::Absent | VoiceState::Unconnected(None) => None,
        };
        // Whoever borrowed the session loses it with the call.
        self.voices.lent.remove(&self.guild);
        match &self.voices.backing {
            Backing::Manager(manager) => manager.remove(self.guild).await.map(|()| channel),
            // Tests: the one standalone call is not registered anywhere. One
            // that reports a channel leaves it; one in none has no call.
            #[cfg(any(test, feature = "test-support"))]
            Backing::Offline { channel: now, .. } => {
                let left = now
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                left.map(|_| channel).ok_or(JoinError::NoCall)
            },
        }
    }

    /// The one primitive: lock the call, run a NON-async closure, unlock.
    /// `None` if no call is registered. Nothing else in this module locks.
    async fn with<R>(&self, f: impl FnOnce(&mut Call) -> R) -> Option<R> {
        let call = self.call()?;
        let mut guard = call.lock().await;
        Some(f(&mut guard))
    }

    pub async fn state(&self) -> VoiceState {
        #[cfg(any(test, feature = "test-support"))]
        if let Backing::Offline { .. } = &self.voices.backing {
            return self
                .with(|_| self.voices.offline_channel_state())
                .await
                .unwrap_or(VoiceState::Absent);
        }
        self.with(|call| state_of(call))
            .await
            .unwrap_or(VoiceState::Absent)
    }

    /// `Some` only when the connection is complete.
    pub async fn channel(&self) -> Option<ChannelId> {
        match self.state().await {
            VoiceState::Connected(channel) => Some(channel),
            VoiceState::Absent | VoiceState::Unconnected(_) => None,
        }
    }

    /// Guarded against panics. `false` if no call is registered.
    pub async fn add_handler<H: EventHandler + 'static>(&self, event: Event, handler: H) -> bool {
        self.with(|call| add_guarded_global(call, event, handler))
            .await
            .is_some()
    }

    /// Remove every voice-wide handler, then add these, under one lock.
    /// `false` if no call is registered.
    pub async fn replace_handlers(&self, handlers: Vec<(Event, Box<dyn EventHandler>)>) -> bool {
        self.with(|call| {
            call.remove_all_global_events();
            for (event, handler) in handlers {
                add_guarded_global(call, event, BoxedHandler(handler));
            }
        })
        .await
        .is_some()
    }

    /// Lend this guild's voice session to another player (Lavalink): read
    /// the connection, then disconnect songbird's driver from it, keeping the
    /// call joined. `None`, and nothing changed, if there is no complete
    /// connection to lend. Lending a lent session lends it again.
    ///
    /// 🪤 While lent, a voice server move makes songbird connect again on its
    /// own (`Call::update_server`), which takes the session back from the
    /// borrower; the borrower sees its voice socket close and gives it back.
    pub async fn lend_session(&self) -> Option<VoiceSession> {
        let session = self
            .with(|call| {
                let info = call.current_connection()?.clone();
                let driver: &mut Driver = call;
                driver.leave();
                Some(VoiceSession {
                    endpoint: info.endpoint,
                    session_id: info.session_id,
                    token: info.token,
                    channel: ChannelId::new(info.channel_id.get()),
                })
            })
            .await
            .flatten()?;
        self.voices.lent.insert(self.guild);
        Some(session)
    }

    /// Take a lent session back: songbird's driver connects to the call's
    /// current connection again. The borrower must have let go first. `true`
    /// if songbird is connected again (or nothing was lent); `false` if the
    /// reconnect failed or took longer than ten seconds. Either way the
    /// session is no longer counted as lent.
    pub async fn reclaim_session(&self) -> bool {
        if self.voices.lent.remove(&self.guild).is_none() {
            return true;
        }
        let connecting = self
            .with(|call| {
                let info = call.current_connection()?.clone();
                let driver: &mut Driver = call;
                Some(driver.connect(info))
            })
            .await
            .flatten();
        let Some(connecting) = connecting else {
            tracing::warn!(guild = %self.guild, "no voice connection to take back from Lavalink");
            return false;
        };
        // Awaited without the call's lock: the gateway events need it.
        match tokio::time::timeout(RECLAIM_WITHIN, connecting).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(guild = %self.guild, %error, "songbird could not take the voice session back");
                false
            },
            Err(_) => {
                tracing::warn!(guild = %self.guild, "songbird took too long to take the voice session back");
                false
            },
        }
    }

    /// Whether this guild's voice session is lent to another player.
    #[must_use]
    pub fn is_lent(&self) -> bool {
        self.voices.lent.contains(&self.guild)
    }

    /// For the songbird player and the theme only. `None` if no call is
    /// registered.
    pub(in crate::music) async fn on_driver<R>(
        &self,
        f: impl FnOnce(&mut Driver) -> R,
    ) -> Option<R> {
        self.with(|call| f(call)).await
    }
}

/// Observers and fixtures for the tests of this module (and its children).
#[cfg(test)]
impl Voice {
    /// Whether the call is self-deafened. `None` if no call is registered.
    async fn is_deaf(&self) -> Option<bool> {
        self.with(|call| call.is_deaf()).await
    }

    /// songbird's bare `Call::leave`: it sends the leave but keeps the call
    /// registered (and its `self_deaf`), unlike [`Voice::leave`].
    async fn bare_leave(&self) -> Result<(), JoinError> {
        let call = self.call().expect("a call is registered");
        #[expect(
            clippy::disallowed_methods,
            reason = "the test needs songbird's bare leave: no queue, no audit"
        )]
        let left = call.lock().await.leave().await;
        left
    }

    /// Whether the call's lock is free right now.
    fn lock_is_free(&self) -> bool {
        self.call().is_some_and(|call| call.try_lock().is_ok())
    }
}

/// An offline manager whose gateway messages land in the returned receiver.
/// Nothing answers a join, so it times out after `gateway_timeout`.
#[cfg(test)]
async fn voices_with_shard(
    gateway_timeout: std::time::Duration,
) -> (
    Voices,
    futures::channel::mpsc::UnboundedReceiver<serenity::gateway::ShardRunnerMessage>,
) {
    use serenity::gateway::VoiceGatewayManager;
    lasting_scheduler();
    let voices = Voices::new(songbird::Config::default().gateway_timeout(Some(gateway_timeout)));
    let Backing::Manager(manager) = &voices.backing else {
        unreachable!("Voices::new is manager-backed");
    };
    manager.initialise_client_data(1, UserId::new(2));
    let (tx, rx) = futures::channel::mpsc::unbounded();
    manager.register_shard(0, tx).await;
    (voices, rx)
}

/// A boxed handler is itself a handler, so `replace_handlers` can guard it.
struct BoxedHandler(Box<dyn EventHandler>);

#[async_trait]
impl EventHandler for BoxedHandler {
    async fn act(&self, ctx: &songbird::EventContext<'_>) -> Option<Event> {
        self.0.act(ctx).await
    }
}

/// The panic guard, for every non-track handler. Moved here from
/// `songbird_player`, which forwards to it.
pub(crate) fn add_guarded_global<H: EventHandler + 'static>(
    call: &mut Call,
    event: Event,
    handler: H,
) {
    #[expect(
        clippy::disallowed_methods,
        reason = "the guard: this is the one place a global handler is registered"
    )]
    call.add_global_event(event, super::songbird_player::Guarded(handler));
}

#[cfg(test)]
mod tests {
    use super::{VoiceSession, VoiceState, Voices};
    use serenity::{
        all::{ChannelId, GuildId},
        async_trait,
    };
    use songbird::{Event, EventContext, EventHandler};
    use std::time::Duration;

    struct Nop;

    #[async_trait]
    impl EventHandler for Nop {
        async fn act(&self, _: &EventContext<'_>) -> Option<Event> {
            None
        }
    }

    fn periodic() -> Event {
        Event::Periodic(Duration::from_secs(60), None)
    }

    #[test]
    fn a_clone_is_the_same_manager_and_a_new_one_is_not() {
        let a = Voices::new(songbird::Config::default());
        let b = Voices::new(songbird::Config::default());
        assert!(a.same_manager(&a.clone()));
        assert!(!a.same_manager(&b));
        assert!(!a.same_manager(&Voices::offline()));
    }

    #[tokio::test]
    async fn an_unregistered_guild_is_absent() {
        let voices = Voices::new(songbird::Config::default());
        let v = voices.of(GuildId::new(5));
        assert_eq!(v.state().await, VoiceState::Absent);
        assert_eq!(v.channel().await, None);
        assert!(!v.add_handler(periodic(), Nop).await);
        assert_eq!(v.on_driver(|_| 1).await, None);
    }

    #[tokio::test]
    async fn a_registered_call_with_no_connection_is_not_connected() {
        let voices = Voices::new(songbird::Config::default());
        voices.register(GuildId::new(5));
        assert_eq!(
            voices.of(GuildId::new(5)).state().await,
            VoiceState::Unconnected(None)
        );
        assert_eq!(voices.of(GuildId::new(5)).channel().await, None);
        assert_eq!(
            voices.snapshot().await,
            vec![(GuildId::new(5), VoiceState::Unconnected(None))]
        );
    }

    #[tokio::test]
    async fn an_offline_voice_reports_the_channel_it_was_given() {
        let v = Voices::offline_in(ChannelId::new(9)).of(GuildId::new(1));
        assert_eq!(v.state().await, VoiceState::Connected(ChannelId::new(9)));
        assert_eq!(v.channel().await, Some(ChannelId::new(9)));
        assert_eq!(Voices::offline().of(GuildId::new(1)).channel().await, None);
    }

    #[tokio::test]
    async fn replacing_handlers_clears_before_it_adds() {
        let v = Voices::offline().of(GuildId::new(1));
        assert!(v.add_handler(periodic(), Nop).await);
        assert!(v.replace_handlers(vec![]).await);
        // And with handlers to add, on a registered call.
        assert!(v.replace_handlers(vec![(periodic(), Box::new(Nop))]).await);
        let absent = Voices::new(songbird::Config::default()).of(GuildId::new(5));
        assert!(!absent.replace_handlers(vec![]).await);
        // `remove_all_global_events` and the adds run inside ONE use of
        // `with`; songbird exposes no handler count, so the reviewer checks
        // that by reading.
    }

    #[tokio::test]
    async fn a_voice_read_does_not_wait_for_a_stuck_reader_of_the_player() {
        let v = Voices::offline_in(ChannelId::new(9)).of(GuildId::new(1));
        let player = v.clone();
        // A player that used the driver and then never answers: the closure
        // is done, so the lock must be too.
        let stuck = tokio::spawn(async move {
            assert_eq!(player.on_driver(|_| ()).await, Some(()));
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        let read = tokio::time::timeout(Duration::from_millis(200), v.channel())
            .await
            .expect("a read must not wait for a stuck player");
        assert_eq!(read, Some(ChannelId::new(9)));
        stuck.abort();
    }

    #[tokio::test]
    async fn on_driver_runs_on_a_registered_call() {
        assert_eq!(
            Voices::offline().of(GuildId::new(1)).on_driver(|_| 7).await,
            Some(7)
        );
    }

    #[tokio::test]
    async fn a_call_with_no_connection_lends_nothing() {
        let v = Voices::offline().of(GuildId::new(1));
        assert_eq!(v.lend_session().await, None);
        assert!(!v.is_lent());
        // Nothing lent: nothing to take back, and that is not a failure.
        assert!(v.reclaim_session().await);
    }

    #[tokio::test]
    async fn a_session_never_prints_its_token() {
        let session = VoiceSession {
            endpoint: "e".into(),
            session_id: "s".into(),
            token: "secret-token".into(),
            channel: ChannelId::new(9),
        };
        assert!(!format!("{session:?}").contains("secret-token"));
    }

    #[tokio::test]
    async fn leaving_forgets_a_lent_session() {
        let voices = Voices::new(songbird::Config::default());
        let v = voices.of(GuildId::new(1));
        voices.lent.insert(GuildId::new(1));
        assert!(v.is_lent());
        voices.register(GuildId::new(1));
        let _ = v.leave().await;
        assert!(!v.is_lent());
    }
}
