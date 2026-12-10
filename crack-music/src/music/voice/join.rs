use super::{disconnect, Voice};
use crate::music::{
    audit::{Actor, BotReason},
    perms::JoinPermit,
    MusicData,
};
use songbird::error::JoinError;

/// Join the channel a [`JoinPermit`] was issued for.
///
/// **The crate's only way into voice**, and it joins self-deafened. Taking the
/// permit by value is what makes that enforceable rather than aspirational:
/// `ensure_can_join` is its only constructor, so a join that skipped the
/// permission gate does not typecheck. This is the compiler doing the job
/// `join_site_guard_tests` was scanning source text to approximate.
///
/// Because there is one implementation, every join site gets the same failure
/// handling. They used to get three different ones (#502): `do_join` dropped
/// the connectionless `Call`, `join_vc` called `leave` -- which clears the
/// connection but deliberately keeps the handler registered, so the stale
/// entry survived exactly as if nothing had been done -- and the `/gp`
/// restart-resume did neither.
pub async fn join_permitted(data: &MusicData, permit: JoinPermit) -> Result<Voice, JoinError> {
    let (guild_id, channel_id) = permit.into_parts();
    let voice = data.voices.of(guild_id);
    let joined = voice.join_deafened(channel_id).await;
    match joined {
        Ok(()) => Ok(voice),
        Err(err) => match (voice.channel().await == Some(channel_id)).then(|| voice.clone()) {
            Some(voice) => {
                // The handshake reported a problem but the connection is up.
                // Worth a line: a recovered join should be distinguishable in
                // the log from a clean one.
                tracing::warn!("Join into {channel_id:?} reported {err:?} but connected");
                Ok(voice)
            },
            None => {
                tracing::warn!("Error joining channel: {:?}", err);
                // Drop the connectionless Call, or the next join finds it and
                // reports success without ever trying. songbird's `remove` is
                // `leave(..)?` *then* `calls.remove(..)`, so a failing leave
                // skips the removal -- log it rather than discarding the only
                // signal that the Call is still registered.
                //
                // 🪤 Guarded on there being NO connection at all. The arm
                // above is also taken when we are connected to a *different*
                // channel -- the concurrent-`/gp`-resume race `expect` exists
                // for -- and `remove` is `leave` then drop, so removing here
                // would disconnect that live session and bin its queue.
                if voice.channel().await.is_none() {
                    if let Err(e) =
                        disconnect(data, guild_id, Actor::bot(BotReason::JoinCleanup)).await
                    {
                        tracing::warn!(
                            "Could not remove the connectionless Call for {guild_id:?}: {e:?}. \
                             A later join may find it and skip the permission gate."
                        );
                    }
                }
                Err(err)
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use crate::music::voice::voices_with_shard;
    use futures::channel::mpsc::UnboundedReceiver;
    use serenity::all::{ChannelId, GuildId};
    use serenity::gateway::ShardRunnerMessage;
    use songbird::error::JoinError;
    use std::time::Duration;

    const G: GuildId = GuildId::new(7);
    const C: ChannelId = ChannelId::new(70);

    /// (channel, self_deaf) of every voice-state update sent for G, in order.
    fn voice_updates(
        rx: &mut UnboundedReceiver<ShardRunnerMessage>,
    ) -> Vec<(Option<ChannelId>, bool)> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ShardRunnerMessage::UpdateVoiceState {
                guild_id,
                channel_id,
                self_deaf,
                ..
            } = msg
            {
                if guild_id == G {
                    out.push((channel_id, self_deaf));
                }
            }
        }
        out
    }

    #[tokio::test]
    async fn first_join_ends_self_deafened_and_never_sends_a_leave() {
        let (voices, mut rx) = voices_with_shard(Duration::from_millis(50)).await;
        let err = voices
            .of(G)
            .join_deafened(C)
            .await
            .expect_err("nothing answers offline");
        assert!(matches!(err, JoinError::TimedOut), "{err:?}");
        let sent = voice_updates(&mut rx);
        assert!(
            sent.iter().all(|(ch, _)| *ch == Some(C)),
            "a leave was sent: {sent:?}"
        );
        assert_eq!(sent.last(), Some(&(Some(C), true)), "{sent:?}");
    }

    #[tokio::test]
    async fn a_failed_stage_1_does_not_deafen() {
        let (voices, rx) = voices_with_shard(Duration::from_millis(50)).await;
        // The shard's sender is still registered but nothing receives: the
        // gateway send fails, so stage 1 fails.
        drop(rx);
        voices
            .of(G)
            .join_deafened(C)
            .await
            .expect_err("the gateway send fails");
        assert_eq!(
            voices.of(G).is_deaf().await,
            Some(false),
            "deafened after a failed join"
        );
    }

    #[tokio::test]
    async fn a_rejoin_by_a_deaf_call_does_not_deafen_again() {
        let (voices, mut rx) = voices_with_shard(Duration::from_millis(50)).await;
        let voice = voices.of(G);
        voice.join_deafened(C).await.expect_err("times out");
        // songbird keeps `self_deaf` across a leave (which sends a null update).
        voice.bare_leave().await.expect("leave");
        let _ = voice_updates(&mut rx);
        voice.join_deafened(C).await.expect_err("times out");
        assert_eq!(voice_updates(&mut rx), vec![(Some(C), true)]);
    }

    #[tokio::test]
    async fn the_call_lock_is_free_while_stage_2_waits() {
        use futures::StreamExt;
        // Long enough that stage 2 cannot end during the check.
        let (voices, mut rx) = voices_with_shard(Duration::from_secs(10)).await;
        let voice = voices.of(G);
        let joining = tokio::spawn({
            let voice = voice.clone();
            async move { voice.join_deafened(C).await }
        });
        // The deafen is the last thing sent while the lock is held, so once
        // it arrives stage 1 is done and stage 2 is being awaited.
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = rx.next().await {
                if matches!(
                    msg,
                    ShardRunnerMessage::UpdateVoiceState {
                        channel_id: Some(_),
                        self_deaf: true,
                        ..
                    }
                ) {
                    break;
                }
            }
        })
        .await
        .expect("the deafen was never sent");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !voice.lock_is_free() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the Call lock is held across stage 2");
        joining.abort();
    }
}
