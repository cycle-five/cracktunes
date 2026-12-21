//! The tracked-message mechanics shared by the per-server panels (the
//! now-playing status, the queue): where a tracked message goes next, and how
//! to edit, delete or send it against a [`Transport`].

use crate::messaging::render::Rendered;
use crate::messaging::transport::{Transport, TransportError};
use serenity::all::{GenericChannelId, GuildId, MessageId};

/// A message a panel has on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tracked {
    pub channel: GenericChannelId,
    pub id: MessageId,
}

/// How to bring a panel up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Still the newest message in its channel: change it in place.
    Edit,
    /// Something was posted since, or it is in another channel: delete it and
    /// send a new one.
    Replace,
    /// Nothing is tracked: send one.
    Send,
}

/// What an in-place edit found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edited {
    Done,
    /// The message no longer exists (`TransportError::UnknownMessage`).
    Gone,
    Failed,
}

/// 🔑 Discord ids grow with time, so a panel is still at the bottom exactly
/// when the channel's last message is not newer than it. A cached id *older*
/// than ours is our own send not yet echoed back through the gateway, which is
/// still "nothing posted since". An unknown last message (channel not cached)
/// moves rather than guesses.
pub fn placement(
    current: Option<&Tracked>,
    target: GenericChannelId,
    channel_last: Option<MessageId>,
) -> Placement {
    let Some(current) = current else {
        return Placement::Send;
    };
    if current.channel != target {
        return Placement::Replace;
    }
    match channel_last {
        Some(last) if last <= current.id => Placement::Edit,
        _ => Placement::Replace,
    }
}

/// The newest message id known in `target`: the cache's, or a reply the caller just posted
/// there and whose gateway echo may not have arrived yet. A reply in another channel says
/// nothing about `target`.
pub fn newest_known(
    cached: Option<MessageId>,
    after: Option<(GenericChannelId, MessageId)>,
    target: GenericChannelId,
) -> Option<MessageId> {
    // `None < Some`, so the max keeps whichever is known, and the newest.
    cached.max(
        after
            .filter(|(channel, _)| *channel == target)
            .map(|(_, id)| id),
    )
}

/// Edit `at` in place. A failure is logged, naming `what`.
pub async fn edit(transport: &dyn Transport, at: Tracked, out: Rendered, what: &str) -> Edited {
    match transport.edit(at.channel, at.id, out).await {
        Ok(()) => Edited::Done,
        Err(TransportError::UnknownMessage) => Edited::Gone,
        Err(TransportError::Other(err)) => {
            tracing::warn!("{what}: could not edit {} in {}: {err}", at.id, at.channel);
            Edited::Failed
        },
    }
}

/// Delete `at`. A message already gone is fine; other errors are logged.
pub async fn remove(transport: &dyn Transport, at: Tracked, what: &str) {
    match transport.delete(at.channel, at.id).await {
        Ok(()) | Err(TransportError::UnknownMessage) => {},
        Err(TransportError::Other(err)) => {
            tracing::warn!(
                "{what}: could not delete {} in {}: {err}",
                at.id,
                at.channel
            )
        },
    }
}

/// Send `out` to `target`. A failure is logged and yields None.
pub async fn send(
    transport: &dyn Transport,
    target: GenericChannelId,
    out: Rendered,
    what: &str,
) -> Option<Tracked> {
    match transport.send(target, out).await {
        Ok(id) => Some(Tracked {
            channel: target,
            id,
        }),
        Err(err) => {
            tracing::warn!("{what}: could not send to {target}: {err:?}");
            None
        },
    }
}

/// Edit in place while still the newest in `target`, else delete and send at
/// the bottom. `after` is a visible reply the caller just posted (see
/// [`newest_known`]). A failed edit or send returns None.
pub async fn float(
    transport: &dyn Transport,
    current: Option<Tracked>,
    guild: GuildId,
    target: GenericChannelId,
    out: Rendered,
    after: Option<(GenericChannelId, MessageId)>,
    what: &str,
) -> Option<Tracked> {
    let last = newest_known(transport.last_message_id(guild, target), after, target);
    match (placement(current.as_ref(), target, last), current) {
        (Placement::Edit, Some(at)) => match edit(transport, at, out.clone(), what).await {
            Edited::Done => return Some(at),
            // Deleted by hand or by `/clean`: a fresh one is sent below.
            Edited::Gone => {},
            Edited::Failed => return None,
        },
        (Placement::Replace, Some(at)) => remove(transport, at, what).await,
        _ => {},
    }
    send(transport, target, out, what).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::test_support::{FakeTransport, Op};

    const GUILD: GuildId = GuildId::new(1);

    fn ch(id: u64) -> GenericChannelId {
        GenericChannelId::new(id)
    }

    fn tracked(channel: u64, id: u64) -> Tracked {
        Tracked {
            channel: ch(channel),
            id: MessageId::new(id),
        }
    }

    fn embed() -> Rendered {
        Rendered::card(crack_model::Card {
            title: Some("panel".into()),
            ..crack_model::Card::default()
        })
    }

    // ---- placement ----

    #[test]
    fn nothing_tracked_is_sent() {
        assert_eq!(
            placement(None, ch(5), Some(MessageId::new(9))),
            Placement::Send
        );
    }

    #[test]
    fn a_panel_in_another_channel_is_moved() {
        let current = tracked(5, 100);
        assert_eq!(
            placement(Some(&current), ch(6), Some(MessageId::new(100))),
            Placement::Replace
        );
    }

    #[test]
    fn a_message_posted_since_moves_the_panel() {
        let current = tracked(5, 100);
        assert_eq!(
            placement(Some(&current), ch(5), Some(MessageId::new(101))),
            Placement::Replace
        );
    }

    #[test]
    fn a_quiet_channel_edits_in_place() {
        let current = tracked(5, 100);
        assert_eq!(
            placement(Some(&current), ch(5), Some(MessageId::new(100))),
            Placement::Edit
        );
    }

    /// Our own send has not echoed back through the gateway yet, so the cache
    /// still holds an older id. That is not "someone posted".
    #[test]
    fn our_own_send_not_yet_echoed_still_edits() {
        let current = tracked(5, 100);
        assert_eq!(
            placement(Some(&current), ch(5), Some(MessageId::new(99))),
            Placement::Edit
        );
    }

    #[test]
    fn an_uncached_channel_moves_rather_than_guesses() {
        let current = tracked(5, 100);
        assert_eq!(placement(Some(&current), ch(5), None), Placement::Replace);
    }

    // ---- newest_known ----

    fn reply(channel: u64, id: u64) -> Option<(GenericChannelId, MessageId)> {
        Some((ch(channel), MessageId::new(id)))
    }

    #[test]
    fn with_no_reply_the_cache_is_the_newest_known() {
        assert_eq!(
            newest_known(Some(MessageId::new(100)), None, ch(5)),
            Some(MessageId::new(100))
        );
        assert_eq!(newest_known(None, None, ch(5)), None);
    }

    /// The reply's gateway echo has not arrived, and the channel is not even
    /// cached: the reply is still known to be there.
    #[test]
    fn a_reply_in_the_target_is_known_before_the_cache_hears_of_it() {
        assert_eq!(
            newest_known(None, reply(5, 101), ch(5)),
            Some(MessageId::new(101))
        );
    }

    #[test]
    fn a_reply_in_another_channel_says_nothing_about_the_target() {
        assert_eq!(
            newest_known(Some(MessageId::new(100)), reply(6, 101), ch(5)),
            Some(MessageId::new(100))
        );
        assert_eq!(newest_known(None, reply(6, 101), ch(5)), None);
    }

    #[test]
    fn a_reply_newer_than_the_cache_wins() {
        assert_eq!(
            newest_known(Some(MessageId::new(100)), reply(5, 101), ch(5)),
            Some(MessageId::new(101))
        );
    }

    /// Someone chatted after the reply, and the cache has already heard.
    #[test]
    fn a_cache_newer_than_the_reply_wins() {
        assert_eq!(
            newest_known(Some(MessageId::new(102)), reply(5, 101), ch(5)),
            Some(MessageId::new(102))
        );
    }

    // ---- edit ----

    #[tokio::test]
    async fn edit_that_works_is_done() {
        let fake = FakeTransport::default();
        let got = edit(&fake, tracked(5, 100), embed(), "panel").await;
        assert_eq!(got, Edited::Done);
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
    }

    #[tokio::test]
    async fn edit_of_a_deleted_message_is_gone() {
        let fake = FakeTransport::default();
        *fake.edit_error.lock().unwrap() = Some(TransportError::UnknownMessage);
        let got = edit(&fake, tracked(5, 100), embed(), "panel").await;
        assert_eq!(got, Edited::Gone);
    }

    #[tokio::test]
    async fn edit_that_errors_is_failed() {
        let fake = FakeTransport::default();
        *fake.edit_error.lock().unwrap() =
            Some(TransportError::Other("Missing Permissions".into()));
        let got = edit(&fake, tracked(5, 100), embed(), "panel").await;
        assert_eq!(got, Edited::Failed);
    }

    // ---- remove ----

    #[tokio::test]
    async fn remove_deletes_the_message() {
        let fake = FakeTransport::default();
        remove(&fake, tracked(5, 100), "panel").await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
    }

    #[tokio::test]
    async fn remove_of_an_unknown_message_is_fine() {
        let fake = FakeTransport::default();
        *fake.delete_error.lock().unwrap() = Some(TransportError::UnknownMessage);
        remove(&fake, tracked(5, 100), "panel").await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
    }

    #[tokio::test]
    async fn remove_that_errors_does_not_panic() {
        let fake = FakeTransport::default();
        *fake.delete_error.lock().unwrap() =
            Some(TransportError::Other("Missing Permissions".into()));
        remove(&fake, tracked(5, 100), "panel").await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
    }

    // ---- send ----

    #[tokio::test]
    async fn send_returns_what_was_posted() {
        let fake = FakeTransport::default();
        let got = send(&fake, ch(5), embed(), "panel").await;
        assert_eq!(got, Some(tracked(5, 1000)));
        assert_eq!(fake.ops(), vec![Op::Send(5)]);
    }

    #[tokio::test]
    async fn a_failed_send_is_none() {
        let fake = FakeTransport::default();
        *fake.send_error.lock().unwrap() = Some(TransportError::Other("Missing Access".into()));
        let got = send(&fake, ch(5), embed(), "panel").await;
        assert_eq!(got, None);
    }

    // ---- float ----

    #[tokio::test]
    async fn float_with_nothing_tracked_sends() {
        let fake = FakeTransport::default();
        let got = float(&fake, None, GUILD, ch(5), embed(), None, "panel").await;
        assert_eq!(fake.ops(), vec![Op::Send(5)]);
        assert_eq!(got, Some(tracked(5, 1000)));
    }

    #[tokio::test]
    async fn float_in_a_quiet_channel_edits_in_place() {
        let fake = FakeTransport::default().with_last(100);
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
        assert_eq!(got, Some(tracked(5, 100)));
    }

    #[tokio::test]
    async fn float_after_chat_deletes_and_sends_at_the_bottom() {
        let fake = FakeTransport::default().with_last(101);
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100), Op::Send(5)]);
        assert_eq!(got, Some(tracked(5, 1000)));
    }

    #[tokio::test]
    async fn float_whose_edit_finds_the_message_gone_sends() {
        let fake = FakeTransport::default().with_last(100);
        *fake.edit_error.lock().unwrap() = Some(TransportError::UnknownMessage);
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100), Op::Send(5)]);
        assert_eq!(got, Some(tracked(5, 1000)));
    }

    #[tokio::test]
    async fn float_whose_edit_fails_returns_none_without_sending() {
        let fake = FakeTransport::default().with_last(100);
        *fake.edit_error.lock().unwrap() =
            Some(TransportError::Other("Missing Permissions".into()));
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
        assert_eq!(got, None);
    }

    #[tokio::test]
    async fn float_in_another_channel_deletes_the_old_one() {
        let fake = FakeTransport::default().with_last(100);
        let got = float(
            &fake,
            Some(tracked(4, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Delete(4, 100), Op::Send(5)]);
        assert_eq!(got, Some(tracked(5, 1000)));
    }

    #[tokio::test]
    async fn float_below_an_unechoed_reply_moves() {
        let fake = FakeTransport::default().with_last(100);
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            reply(5, 101),
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100), Op::Send(5)]);
        assert_eq!(got, Some(tracked(5, 1000)));
    }

    #[tokio::test]
    async fn float_whose_send_fails_is_none() {
        let fake = FakeTransport::default().with_last(101);
        *fake.send_error.lock().unwrap() = Some(TransportError::Other("Missing Access".into()));
        let got = float(
            &fake,
            Some(tracked(5, 100)),
            GUILD,
            ch(5),
            embed(),
            None,
            "panel",
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100), Op::Send(5)]);
        assert_eq!(got, None);
    }
}
