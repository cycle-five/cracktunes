//! Per-guild playback ownership and queue exclusion.
//!
//! Two concepts, deliberately not merged, because their lifetimes differ by
//! three orders of magnitude:
//!
//! * **Ownership** ([`PlaybackOwner`]) -- long-lived and declarative. Who owns
//!   playback in this guild. Claimed by a voice game and released at game end,
//!   checked cheaply, and **fails fast**.
//! * **Exclusion** ([`QueueGuard`]) -- short-lived and operational. A per-guild
//!   mutex serialising queue mutation, held for milliseconds.
//!
//! # 🔑 Ownership follows the game lifecycle
//!
//! Call [`crate::music::MusicData::claim_playback`] and
//! [`crate::music::MusicData::release_playback`] when adding or removing the
//! game. A claim that outlives its game would block `/play` indefinitely.
//!
//! # 🪤 Lock ordering: queue lease FIRST, songbird's `Call` SECOND
//!
//! **Never the reverse.** Two per-guild locks taken in opposite orders by two
//! concurrent tasks is a textbook AB-BA deadlock.
//!
//! The two locks are:
//!
//! 1. the exclusion mutex behind [`crate::music::MusicData::lock_queue`] (via `queue_locks`)
//! 2. **songbird's `Arc<Mutex<Call>>`**, which is per-guild — songbird keys one
//!    `Call` per guild in its manager
//!
//! ⚠️ An earlier version of this comment claimed the second lock had been
//! deleted along with `JoinVCToken` (#481) and that the rule was therefore
//! vacuous. **That was wrong.** `JoinVCToken` was backed by a *third*,
//! never-taken lock (`Data::join_vc_tokens`); deleting it changed nothing about
//! the two locks that are actually taken. The rule below is live and always has
//! been.
//!
//! Every queue-mutating site takes them in this order today, verified:
//!
//! ```text
//! pause.rs:30/32   skip.rs:36/37   skip.rs:123/124   stop.rs:37/38
//! clear.rs:41/42   remove.rs:60/61 shuffle.rs:38/39  shuffle.rs:80/81
//! resume.rs:37/39  voteskip.rs:58/59                 track_end.rs:148/152
//! gp.rs:2296/2298, 3089/3091, 3293/3294, 3421/3422, 3524/3525
//! ```
//!
//! In each, `lock_queue` comes first and `call.lock()` second.
//!
//! 🪤 **A reversal does not stay contained to the two commands that caused
//! it.** songbird dispatches track events inline (see `src/events/store.rs:89`
//! and `:130`), so a task parked on either lock also blocks that event store's
//! dispatch loop for the guild: playback and event handling wedge until
//! restart, not just the two commands.
//!
//! # Why this rule is a comment rather than an assertion
//!
//! A `debug_assert` in `lock_queue` has no sound signal to check. The only
//! cheap one available is "is this guild's `Call` mutex contended right now",
//! via `try_lock` from a task that does not hold it — and `tokio::sync::Mutex`
//! has no task-affinity introspection, so that cannot distinguish *this task is
//! mid-violation* from *a sibling command for the same guild is legitimately
//! mid-mutation*, which is normal: exclusion is held for milliseconds and two
//! commands for one guild are free to interleave.
//!
//! A sound version needs task-local state set for the lifetime of a
//! [`QueueGuard`] and checked wherever `Call` is locked. **That is the price of
//! enforcing this mechanically; until someone pays it, this paragraph is the
//! only enforcement the rule has.**
//!
//! Three independent reviews traced every site that takes the queue lock — the
//! 16 pre-existing `lock_queue` sites plus the six added alongside this lease —
//! and every one drops its [`QueueGuard`] before doing Discord HTTP, so a guard
//! is never held across a slow `.await`. That property is worth preserving on
//! its own merits, and it is why the ordering has not yet bitten in practice.

use crack_common::errors::CrackedError;
use dashmap::mapref::entry::Entry;
use serenity::all::GuildId;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Who owns playback in a guild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackOwner {
    /// Nobody owns playback; ordinary music commands may mutate the queue.
    #[default]
    Free,
    /// A `/gp` game owns playback for the duration of the game.
    Game,
    /// Finish the Lyrics owns playback during its rounds.
    FinishLyrics,
}

impl PlaybackOwner {
    fn allows_queue_access(self, requested: Self) -> bool {
        match requested {
            // A /gp cleanup may run after the game releases playback.
            Self::Game => matches!(self, Self::Free | Self::Game),
            _ => self == requested,
        }
    }
}

/// Proof that the holder may mutate this guild's queue, and that nobody else is
/// doing so concurrently.
///
/// Obtained only from [`crate::music::MusicData::lock_queue`]. The exclusion is released when this
/// is dropped, so do not hold one across a slow operation -- in particular never
/// across track resolution, which takes 8-15s cold.
#[derive(Debug)]
pub struct QueueGuard {
    guild_id: GuildId,
    /// Who holds this guard; every change made under it is recorded as them.
    actor: crate::music::audit::Actor,
    /// A clone of `Data::audit_tx`.
    audit_tx: Option<tokio::sync::mpsc::Sender<crate::music::audit::AuditEvent>>,
    /// Dropping this releases the per-guild mutex. Never read.
    _exclusion: OwnedMutexGuard<()>,
}

impl QueueGuard {
    /// The guild this guard permits mutation in.
    #[must_use]
    pub fn guild_id(&self) -> GuildId {
        self.guild_id
    }

    /// Who this guard acts for.
    #[must_use]
    pub fn actor(&self) -> &crate::music::audit::Actor {
        &self.actor
    }

    /// Record a change made under this guard. Call it only after the change
    /// succeeded. Never waits and never fails: see `audit::emit`.
    pub fn record(
        &self,
        voice: Option<songbird::id::ChannelId>,
        action: crate::music::audit::Action,
    ) {
        crate::music::audit::emit(
            self.audit_tx.as_ref(),
            crate::music::audit::AuditEvent {
                at: chrono::Utc::now(),
                guild_id: self.guild_id,
                voice_channel: voice.map(|c| serenity::all::ChannelId::new(c.get())),
                actor: self.actor.clone(),
                action,
            },
        );
    }
}

impl crate::music::MusicData {
    /// Who owns playback in this guild. A guild with no claim is [`PlaybackOwner::Free`].
    #[must_use]
    pub fn playback_owner(&self, guild_id: GuildId) -> PlaybackOwner {
        self.playback_owners
            .get(&guild_id)
            .map(|owner| *owner)
            .unwrap_or_default()
    }

    /// Take ownership of playback in a guild.
    ///
    /// # Errors
    ///
    /// [`CrackedError::GameInProgress`] if a *different* owner already holds it.
    /// Re-claiming as the current owner succeeds. The game checks its own
    /// entry to prevent two sessions of the same kind starting together.
    pub fn claim_playback(
        &self,
        guild_id: GuildId,
        owner: PlaybackOwner,
    ) -> Result<(), CrackedError> {
        match self.playback_owners.entry(guild_id) {
            Entry::Vacant(slot) => {
                slot.insert(owner);
                Ok(())
            },
            Entry::Occupied(held) if *held.get() == owner => Ok(()),
            Entry::Occupied(_) => Err(CrackedError::GameInProgress),
        }
    }

    /// Give up ownership of playback in a guild.
    ///
    /// Infallible and idempotent. Releasing a guild that owns nothing is a
    /// no-op, not an error: the game-end paths are event-driven and each can
    /// arrive first.
    pub fn release_playback(&self, guild_id: GuildId) {
        self.playback_owners.remove(&guild_id);
    }

    /// Acquire exclusive permission to mutate this guild's queue.
    ///
    /// Game-versus-command fails fast; command-versus-command waits, and the
    /// wait is short because resolution happens outside the guard.
    ///
    /// # Errors
    ///
    /// [`CrackedError::GameInProgress`] when the requested owner cannot access
    /// the queue. A refusal is immediate if ownership is already incompatible.
    ///
    /// `actor` is who every change made under the guard is recorded as.
    pub async fn lock_queue(
        &self,
        guild_id: GuildId,
        as_: PlaybackOwner,
        actor: crate::music::audit::Actor,
    ) -> Result<QueueGuard, CrackedError> {
        // Ownership is checked BEFORE the mutex, deliberately. A caller refused
        // on ownership must not first wait out whoever holds the mutex.
        if !self.playback_owner(guild_id).allows_queue_access(as_) {
            return Err(CrackedError::GameInProgress);
        }

        // 🪤 The `.clone()` matters: a dashmap reference held across the await
        // below deadlocks the shard. Cloning the Arc lets the entry ref drop at
        // the end of this statement.
        let lock = self
            .queue_locks
            .entry(guild_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();

        let exclusion = lock.lock_owned().await;
        // The caller holding the guard may have started a game while we waited.
        if !self.playback_owner(guild_id).allows_queue_access(as_) {
            return Err(CrackedError::GameInProgress);
        }
        Ok(QueueGuard {
            guild_id,
            actor,
            audit_tx: self.audit_tx.clone(),
            _exclusion: exclusion,
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{ops::test_support::test_music_data, MusicData};

    const G: GuildId = GuildId::new(1);
    const H: GuildId = GuildId::new(2);

    fn data() -> MusicData {
        test_music_data()
    }

    #[test]
    fn a_guild_with_no_claim_is_free() {
        assert_eq!(data().playback_owner(G), PlaybackOwner::Free);
    }

    #[test]
    fn claim_then_release_round_trips() {
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game)
            .expect("free guild accepts a claim");
        assert_eq!(d.playback_owner(G), PlaybackOwner::Game);
        d.release_playback(G);
        assert_eq!(d.playback_owner(G), PlaybackOwner::Free);
    }

    #[test]
    fn releasing_a_guild_that_owns_nothing_is_a_no_op() {
        // The game-end paths are event-driven and can each arrive first, so a
        // double release is normal, not an error.
        let d = data();
        d.release_playback(G);
        d.release_playback(G);
        assert_eq!(d.playback_owner(G), PlaybackOwner::Free);
    }

    #[test]
    fn re_claiming_as_the_same_owner_succeeds() {
        // Defensive idempotency: `gp_start` only claims from an Entry::Vacant
        // branch, so this should be unreachable -- but failing here would turn a
        // harmless double-claim into a refused /gp start.
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        d.claim_playback(G, PlaybackOwner::Game)
            .expect("same owner may re-claim");
    }

    #[test]
    fn a_claim_is_per_guild() {
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        assert_eq!(d.playback_owner(H), PlaybackOwner::Free);
    }

    #[tokio::test]
    async fn a_free_guild_hands_out_a_guard() {
        let d = data();
        let guard = d
            .lock_queue(
                G,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            )
            .await
            .expect("free guild locks");
        assert_eq!(guard.guild_id(), G);
    }

    #[tokio::test]
    async fn a_game_owned_guild_refuses_a_non_owner_immediately() {
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        let err = d
            .lock_queue(
                G,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CrackedError::GameInProgress));
    }

    #[tokio::test]
    async fn the_owner_can_still_lock_its_own_queue() {
        // /gp mutates its own queue at four sites; the lease must not lock the
        // owner out of the thing it owns.
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        d.lock_queue(
            G,
            PlaybackOwner::Game,
            crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
        )
        .await
        .expect("the owner may lock");
    }

    #[tokio::test]
    async fn the_refusal_does_not_wait_for_the_mutex() {
        // Fail-fast is the whole point: nobody waits out a half-hour game. If the
        // ownership check happened after the mutex, this would block forever.
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        let _held = d
            .lock_queue(
                G,
                PlaybackOwner::Game,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            )
            .await
            .unwrap();
        let refused = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            d.lock_queue(
                G,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            ),
        )
        .await
        .expect("must refuse without waiting on the mutex");
        assert!(matches!(refused, Err(CrackedError::GameInProgress)));
    }

    #[tokio::test]
    async fn two_lockers_of_a_free_guild_serialise() {
        let d = data();
        let first = d
            .lock_queue(
                G,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            )
            .await
            .unwrap();
        let blocked = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            d.lock_queue(
                G,
                PlaybackOwner::Free,
                crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
            ),
        )
        .await;
        assert!(blocked.is_err(), "the second locker must wait");
        drop(first);
        d.lock_queue(
            G,
            PlaybackOwner::Free,
            crate::music::audit::Actor::bot(crate::music::audit::BotReason::Autopause),
        )
        .await
        .expect("the lock is released on drop");
    }

    #[tokio::test]
    async fn a_waiting_command_cannot_mutate_after_a_game_claims_playback() {
        use crate::music::audit::{Actor, BotReason};

        let d = data();
        let actor = Actor::bot(BotReason::Game);
        let starter = d
            .lock_queue(G, PlaybackOwner::Free, actor.clone())
            .await
            .unwrap();
        let waiting = d.lock_queue(G, PlaybackOwner::Free, actor.clone());
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());

        d.claim_playback(G, PlaybackOwner::FinishLyrics).unwrap();
        drop(starter);

        assert!(matches!(waiting.await, Err(CrackedError::GameInProgress)));
        assert!(matches!(
            d.lock_queue(G, PlaybackOwner::Game, actor.clone()).await,
            Err(CrackedError::GameInProgress)
        ));
        d.lock_queue(G, PlaybackOwner::FinishLyrics, actor.clone())
            .await
            .expect("the voice game owns playback");
        d.release_playback(G);
        assert!(matches!(
            d.lock_queue(G, PlaybackOwner::FinishLyrics, actor.clone())
                .await,
            Err(CrackedError::GameInProgress)
        ));
        d.lock_queue(G, PlaybackOwner::Game, actor)
            .await
            .expect("a Guilty Pleasure game may clean up after releasing playback");
    }

    #[tokio::test]
    async fn a_guard_records_as_its_actor_into_the_audit_channel() {
        use crate::music::audit::{Action, Actor, BotReason};
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let d = MusicData {
            audit_tx: Some(tx),
            ..test_music_data()
        };
        let guard = d
            .lock_queue(G, PlaybackOwner::Free, Actor::bot(BotReason::Autopause))
            .await
            .unwrap();
        guard.record(None, Action::Pause);
        let e = rx.try_recv().expect("recorded");
        assert_eq!(
            (e.guild_id, e.action, e.actor),
            (G, Action::Pause, Actor::bot(BotReason::Autopause))
        );
    }
}
