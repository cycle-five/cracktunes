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
//! # 🔑 Ownership is written only beside the game maps
//!
//! [`crate::music::MusicData::claim_playback`] and [`crate::music::MusicData::release_playback`] are called from
//! *inside* the methods that move a game map, never alongside them. An explicit
//! lease is a second source of truth, and a lease that outlives its game wedges
//! `/play` forever with no game left to end. Co-locating the two writes makes
//! divergence structurally impossible rather than merely unlikely. If you find
//! yourself calling `claim_playback` from a new place, you are adding the bug
//! this design exists to prevent.
//!
//! There are two maps, one per owner:
//!
//! * `/gp` ([`PlaybackOwner::Game`]): `gp_games`, moved by the methods in
//!   crack-gp's `gp::state`.
//! * Finish the Lyrics ([`PlaybackOwner::FinishLyrics`]):
//!   `finish_lyrics_games`. `/finishlyrics start` claims inside the
//!   `Entry::Vacant` branch that inserts the game, and the claim is released
//!   in one place, `GameClaim::end` (crack-core's
//!   `commands::music::finish_lyrics`), which removes the game in the same
//!   step. The game's session owns that `GameClaim` and calls `end` when its
//!   rounds are over; if the session task panics, unwinding drops the
//!   `GameClaim`, and its `Drop` calls `end`. A game therefore cannot outlive
//!   its task with the claim still held.
//!
//! # 🪤 Lock ordering: queue lease FIRST, the call lock is a leaf
//!
//! A guild has two locks that matter: the exclusion mutex behind
//! [`crate::music::MusicData::lock_queue`] (via `queue_locks`), and songbird's
//! lock on the guild's `Call`. Taken in opposite orders by two tasks, they
//! would deadlock (AB-BA).
//!
//! Nothing outside `music::voice` can take the second one any more: no `Call`
//! is passed around, and the owner takes the call lock only inside its own
//! methods, as a leaf. Nothing waits, and no other lock is taken, while it is
//! held. (The one exception: songbird's own `join` and `deafen` in the first
//! stage of a join, and what `Songbird::remove` does internally, which only
//! queue a gateway message.) So the lease can be held across any voice read or write, and the
//! order cannot be broken from outside the voice module. What the lease must
//! still not do is wait on something that never returns (a Discord round trip
//! or a player that does not answer) while it is held: that blocks the guild's
//! other commands, though no longer songbird's gateway handling.
//!
//! 🪤 History: on 2026-12-10 production (v0.48.0) stopped hearing Discord for
//! about two hours. A command held the call lock across a wait that never
//! returned, and serenity's gateway loop takes the same lock. songbird also
//! dispatches track events inline (see `src/events/store.rs:89` and `:130`),
//! so a task parked on the call lock blocks that guild's event dispatch too.
//!
//! # Why the rule is a type and a lint, not an assertion
//!
//! A runtime check has no sound signal: "is this guild's `Call` mutex
//! contended right now" cannot tell a task mid-violation from a sibling command
//! legitimately mid-mutation. So the rule is made unbreakable instead: `Call`
//! is named only in `music::voice` (a clippy ban in `clippy.toml`), and the lock
//! is taken only there, as a leaf.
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
///
/// An enum rather than a bool: each voice game is its own owner, so one game
/// cannot take or clear another's queue lease.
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
    /// The guild's queue, taken when the guard was.
    queue: Arc<crate::music::guild_queue::GuildQueue>,
    /// The guild's voice connection; its channel is what every change is
    /// recorded in.
    voice: crate::music::voice::Voice,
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

    /// The guild's queue, which this guard permits changing.
    #[must_use]
    pub fn queue(&self) -> &Arc<crate::music::guild_queue::GuildQueue> {
        &self.queue
    }

    /// Who this guard acts for.
    #[must_use]
    pub fn actor(&self) -> &crate::music::audit::Actor {
        &self.actor
    }

    /// The guild's voice connection.
    #[must_use]
    pub fn voice(&self) -> &crate::music::voice::Voice {
        &self.voice
    }

    /// Record a change made under this guard, in the channel the voice
    /// connection is in now. Call it only after the change succeeded. Never
    /// fails: see `audit::emit`.
    pub async fn record(&self, action: crate::music::audit::Action) {
        let voice = self.voice.channel().await;
        crate::music::audit::emit(
            self.audit_tx.as_ref(),
            crate::music::audit::AuditEvent {
                at: chrono::Utc::now(),
                guild_id: self.guild_id,
                voice_channel: voice,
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
    /// Re-claiming as the current owner succeeds: the callers claim from inside
    /// an `Entry::Vacant` branch on their game map (`gp_games`,
    /// `finish_lyrics_games`), so a collision should be unreachable, and
    /// failing here would turn a harmless double-claim into a refused start.
    pub fn claim_playback(
        &self,
        guild_id: GuildId,
        owner: PlaybackOwner,
    ) -> Result<(), CrackedError> {
        match self.playback_owners.entry(guild_id) {
            Entry::Vacant(slot) => {
                slot.insert(owner);
                // A guild with no queue yet gets the flag from its first lease.
                if owner == PlaybackOwner::Game {
                    if let Some(queue) = self.queues.existing(guild_id) {
                        queue.set_game(true);
                    }
                }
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
        let released = self.playback_owners.remove(&guild_id);
        // The queue goes back to the guild's own mode at once, not at the
        // next lease.
        if matches!(released, Some((_, PlaybackOwner::Game))) {
            if let Some(queue) = self.queues.existing(guild_id) {
                queue.set_game(false);
            }
        }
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

        let exclusion = self.exclusion(guild_id).await;
        // The caller holding the guard may have started a game while we waited.
        if !self.playback_owner(guild_id).allows_queue_access(as_) {
            return Err(CrackedError::GameInProgress);
        }
        Ok(self.guard_of(guild_id, actor, exclusion))
    }

    /// The guild's lease whoever owns playback, only to give back or finish
    /// what was begun under [`Self::lock_queue`]: a game that starts in between
    /// must not leave a move half done.
    pub(crate) async fn lock_queue_to_undo(
        &self,
        guild_id: GuildId,
        actor: crate::music::audit::Actor,
    ) -> QueueGuard {
        let exclusion = self.exclusion(guild_id).await;
        self.guard_of(guild_id, actor, exclusion)
    }

    async fn exclusion(&self, guild_id: GuildId) -> OwnedMutexGuard<()> {
        // 🪤 The `.clone()` matters: a dashmap reference held across the await
        // below deadlocks the shard. Cloning the Arc lets the entry ref drop at
        // the end of this statement.
        let lock = self
            .queue_locks
            .entry(guild_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();

        lock.lock_owned().await
    }

    fn guard_of(
        &self,
        guild_id: GuildId,
        actor: crate::music::audit::Actor,
        exclusion: OwnedMutexGuard<()>,
    ) -> QueueGuard {
        let queue = self.queues.get(guild_id);
        queue.set_game(self.playback_owner(guild_id) == PlaybackOwner::Game);
        QueueGuard {
            guild_id,
            actor,
            queue,
            voice: self.voices.of(guild_id),
            audit_tx: self.audit_tx.clone(),
            _exclusion: exclusion,
        }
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

    #[tokio::test]
    async fn a_guild_with_no_claim_is_free() {
        assert_eq!(data().playback_owner(G), PlaybackOwner::Free);
    }

    #[tokio::test]
    async fn claim_then_release_round_trips() {
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game)
            .expect("free guild accepts a claim");
        assert_eq!(d.playback_owner(G), PlaybackOwner::Game);
        d.release_playback(G);
        assert_eq!(d.playback_owner(G), PlaybackOwner::Free);
    }

    #[tokio::test]
    async fn a_game_plays_linear_and_its_end_restores_the_chosen_mode_at_once() {
        use crate::music::play_order::PlayMode;
        let d = data();
        d.queues.get(G).set_mode(PlayMode::RoundRobin);
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        assert_eq!(d.queues.get(G).mode(), PlayMode::Linear);
        // A choice made during the game waits for its end.
        d.queues.get(G).set_mode(PlayMode::RoundRobin);
        assert_eq!(d.queues.get(G).mode(), PlayMode::Linear);
        d.release_playback(G);
        assert_eq!(d.queues.get(G).mode(), PlayMode::RoundRobin);
    }

    #[tokio::test]
    async fn releasing_a_guild_that_owns_nothing_is_a_no_op() {
        // The game-end paths are event-driven and can each arrive first, so a
        // double release is normal, not an error.
        let d = data();
        d.release_playback(G);
        d.release_playback(G);
        assert_eq!(d.playback_owner(G), PlaybackOwner::Free);
    }

    #[tokio::test]
    async fn re_claiming_as_the_same_owner_succeeds() {
        // Defensive idempotency: `gp_start` only claims from an Entry::Vacant
        // branch, so this should be unreachable -- but failing here would turn a
        // harmless double-claim into a refused /gp start.
        let d = data();
        d.claim_playback(G, PlaybackOwner::Game).unwrap();
        d.claim_playback(G, PlaybackOwner::Game)
            .expect("same owner may re-claim");
    }

    #[tokio::test]
    async fn a_claim_is_per_guild() {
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
        guard.record(Action::Pause).await;
        let e = rx.try_recv().expect("recorded");
        assert_eq!(
            (e.guild_id, e.action, e.actor),
            (G, Action::Pause, Actor::bot(BotReason::Autopause))
        );
    }
}
