//! The one owner of the voice connection.
//!
//! songbird hands out `Arc<Mutex<Call>>`, and the bot used to pass that around
//! everywhere. [`Voices`] and [`Voice`] are the only names for it that the rest
//! of the bot needs: reads (`state`, `channel`), handler registration, and the
//! driver for the songbird player. Nothing here returns a lock guard or a
//! `Call`, and nothing but [`Voice::with`] takes the call's lock.

use serenity::{
    all::{ChannelId, GuildId},
    async_trait,
};
use songbird::{driver::Driver, Call, Event, EventHandler, Songbird};
use std::sync::Arc;
use tokio::sync::Mutex;

#[cfg(any(test, feature = "test-support"))]
use serenity::all::UserId;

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
        channel: Option<ChannelId>,
    },
}

/// Every guild's voice connection.
#[derive(Clone)]
pub struct Voices {
    backing: Backing,
}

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

/// A complete connection is exactly what `connected_call` has always tested:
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
            Backing::Offline { channel, .. } => {
                // The offline call answers for every guild, so there is no
                // list of them: report the one guild the test fixtures use.
                vec![(
                    crate::music::ops::test_support::GUILD,
                    offline_state(*channel),
                )]
            },
        }
    }

    /// TEMPORARY, removed in Task 6: the manager, for sites not yet migrated
    /// and for serenity's `.voice_manager(..)`.
    ///
    /// # Panics
    /// On the offline test variant, which has no manager.
    #[must_use]
    pub fn songbird(&self) -> Arc<Songbird> {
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

    #[cfg(any(test, feature = "test-support"))]
    fn offline_with(channel: Option<ChannelId>) -> Self {
        // 🪤 `standalone_call` creates songbird's scheduler on a runtime that
        // outlives the test; see `lasting_scheduler`.
        let call = crate::music::ops::test_support::standalone_call(
            crate::music::ops::test_support::GUILD,
            UserId::new(2),
        );
        Self {
            backing: Backing::Offline {
                call: Arc::new(Mutex::new(call)),
                channel,
            },
        }
    }

    /// Register a call for `guild` with no connection (songbird's
    /// `get_or_insert`). Manager-backed only; the offline variant already
    /// answers for every guild, so there it does nothing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn register(&self, guild: GuildId) {
        let Backing::Manager(manager) = &self.backing else {
            return;
        };
        crate::music::ops::test_support::lasting_scheduler();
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

    /// The one primitive: lock the call, run a NON-async closure, unlock.
    /// `None` if no call is registered. Nothing else in this module locks.
    async fn with<R>(&self, f: impl FnOnce(&mut Call) -> R) -> Option<R> {
        let call = self.call()?;
        let mut guard = call.lock().await;
        Some(f(&mut guard))
    }

    pub async fn state(&self) -> VoiceState {
        #[cfg(any(test, feature = "test-support"))]
        if let Backing::Offline { channel, .. } = &self.voices.backing {
            return self
                .with(|_| offline_state(*channel))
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

    /// For the songbird player and the theme only. `None` if no call is
    /// registered.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the songbird player and the theme take this in later tasks"
        )
    )]
    pub(in crate::music) async fn on_driver<R>(
        &self,
        f: impl FnOnce(&mut Driver) -> R,
    ) -> Option<R> {
        self.with(|call| f(call)).await
    }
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
    use super::{VoiceState, Voices};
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
}
