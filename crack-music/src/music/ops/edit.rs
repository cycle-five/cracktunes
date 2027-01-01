//! Queue edits: remove, shuffle, move, clear. Each changes what the queue
//! messages show, so each settles `QueueMessages`.
use super::{begin, Done, OpCx, OpRefused, QueueGuard, Settle, Target};
use crate::music::{
    audit::TrackRef,
    door::{self, Saved},
    policy::Playing,
    queue::{clear_from, clear_from_saved, remove_by_id, shuffle_behind_current},
    remote::{MoveRefused, TrackSummary},
    view::{QueueEntry, Standing},
};
use crack_common::{
    format::{http_url, INLINE_TITLE_MAX},
    message::CrackedMessage,
    messages::REMOVED_QUEUE,
};
use crack_model::{Card, Field};
use serenity::all::UserId;

/// What a remove took out: the first track (and its thumbnail, for the
/// embed) and how many went. No songbird types: crack-web reads this.
#[derive(Debug)]
pub struct Removed {
    pub first: TrackSummary,
    pub thumbnail: Option<String>,
    pub count: usize,
}

#[derive(Debug)]
pub struct Shuffled {
    pub count: usize,
}

#[derive(Debug)]
pub struct Moved {
    pub to: usize,
}

#[derive(Debug)]
pub struct Cleared {
    pub removed: usize,
    /// How many other people's queues were saved.
    pub saved: usize,
}

impl Shuffled {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Shuffle
    }
}

impl Cleared {
    pub fn message(&self) -> CrackedMessage {
        CrackedMessage::Clear.saving(self.saved)
    }
}

/// The single-track `/remove` embed; never panics on missing metadata. The
/// thumbnail is set only from a web URL: an empty or relative one is left out.
pub fn removed_embed(first: &TrackSummary, thumbnail: Option<&str>) -> Card {
    let value = TrackRef {
        title: first.title.clone(),
        url: first.url.clone(),
    }
    .label()
    .linked(INLINE_TITLE_MAX);
    Card {
        fields: vec![Field {
            name: REMOVED_QUEUE.to_string(),
            value,
            inline: false,
        }],
        thumbnail: http_url(thumbnail).map(|t| t.to_string()),
        ..Card::default()
    }
}

/// `Index(n)` is queue position `n`, `Range(a, b)` is `a..=b` (both 1-based
/// as `/remove` takes them, 0 being the playing track), `Id` is by track id.
pub async fn remove(cx: &OpCx, target: Target) -> Result<Done<Removed>, OpRefused> {
    let g = begin(cx).await?;
    remove_on(&g, target).await.map_err(|e| named(cx, e))
}

/// A locked refusal with its owner's name, from the server's member list.
fn named(cx: &OpCx, refused: OpRefused) -> OpRefused {
    let OpRefused::Locked {
        owner: Some(owner),
        name: None,
    } = refused
    else {
        return refused;
    };
    let name = cx.cache.guild(cx.guild_id).and_then(|guild| {
        guild
            .members
            .get(&owner)
            .map(|member| member.display_name().to_owned())
    });
    OpRefused::Locked {
        owner: Some(owner),
        name,
    }
}

/// Refuse when `entry` is part of a locked image.
fn unlocked(entry: &QueueEntry) -> Result<(), OpRefused> {
    if entry.standing == (Standing::Image { locked: true }) {
        return Err(OpRefused::Locked {
            owner: entry.requester_id(),
            name: None,
        });
    }
    Ok(())
}

pub async fn remove_on(g: &QueueGuard, target: Target) -> Result<Done<Removed>, OpRefused> {
    let (first, count) = {
        let queue = g.queue().entries();
        let len = queue.len();
        let (start, until) = match target {
            Target::Id(id) => {
                let pos = queue
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or(OpRefused::Absent)?;
                if pos == 0 {
                    return Err(OpRefused::NowPlaying);
                }
                (pos, pos)
            },
            Target::Index(start) => (start, start),
            Target::Range(start, end) => (start, end),
        };
        if len <= 1 {
            return Err(OpRefused::QueueEmpty);
        }
        let until = until.min(len - 1);
        if start >= len {
            return Err(OpRefused::OutOfRange {
                what: "index",
                got: start,
                min: 1,
                max: len,
            });
        }
        if until < start {
            return Err(OpRefused::OutOfRange {
                what: "until",
                got: until,
                min: start,
                max: len,
            });
        }
        queue[start..=until].iter().try_for_each(unlocked)?;
        let first = queue[start].clone();
        // By id: in round robin a removal can change the order of the rest.
        for entry in &queue[start..=until] {
            remove_by_id(g, entry.id).await;
        }
        (first, until - start + 1)
    };
    // The entry was read before it left, so nothing below can fail: the
    // removal is done and recorded, so it is reported, metadata or not.
    let thumbnail = first.meta.as_ref().and_then(|m| m.thumbnail.clone());
    let first = TrackSummary::from(&first);
    Ok(Done {
        outcome: Removed {
            first,
            thumbnail,
            count,
        },
        settle: Settle::QueueMessages,
        connected: true,
    })
}

/// Shuffle what is queued behind the playing track. A short queue is not
/// refused (`/shuffle` never refused one): `count` is then 0. It is how many
/// are queued behind, or with a locked song among them, how many were
/// shuffled.
pub async fn shuffle(cx: &OpCx) -> Result<Done<Shuffled>, OpRefused> {
    let g = begin(cx).await?;
    shuffle_on(&g).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn shuffle_on(g: &QueueGuard) -> Result<Done<Shuffled>, OpRefused> {
    let entries = g.queue().entries();
    let upcoming = entries.get(1..).unwrap_or_default();
    let locks = upcoming.iter().any(|entry| unlocked(entry).is_err());
    let shuffled = shuffle_behind_current(g).await;
    let count = match upcoming.len() {
        _ if locks => shuffled,
        0 | 1 => 0,
        all => all,
    };
    Ok(Done {
        outcome: Shuffled { count },
        settle: Settle::QueueMessages,
        connected: true,
    })
}

/// `Index(at)`: 1-based queue positions as `/movesong` takes them; `to`
/// likewise. `Id(id)`: `to` is 0-based among upcoming tracks, clamped (the
/// dashboard's move). `Moved.to` is the position used.
pub async fn move_track(cx: &OpCx, target: Target, to: usize) -> Result<Done<Moved>, OpRefused> {
    let g = begin(cx).await?;
    move_on(&g, target, to).await.map_err(|e| named(cx, e))
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn move_on(
    g: &QueueGuard,
    target: Target,
    to: usize,
) -> Result<Done<Moved>, OpRefused> {
    let used = match target {
        Target::Index(at) => {
            let len = g.queue().len();
            if !(at > 0 && at < len) {
                return Err(OpRefused::Invalid("Index for `at` out of bounds"));
            }
            if !(to > 0 && to < len) {
                return Err(OpRefused::Invalid("Index for `to` out of bounds"));
            }
            unlocked(&g.queue().entries()[at])?;
            crate::music::queue::move_track(g, at, to).await;
            to
        },
        Target::Id(id) => {
            // The playing track is refused as playing, locked or not.
            if let Some(entry) = g.queue().entries().iter().skip(1).find(|e| e.id == id) {
                unlocked(entry)?;
            }
            crate::music::queue::move_track_by_id(g, id, to)
                .await
                .map_err(|e| match e {
                    MoveRefused::Absent => OpRefused::Absent,
                    MoveRefused::NowPlaying => OpRefused::NowPlaying,
                    MoveRefused::NotPlaying => OpRefused::NotConnected,
                    MoveRefused::GameInProgress => OpRefused::GameInProgress,
                    MoveRefused::Locked { name } => OpRefused::Locked { owner: None, name },
                })?
        },
        Target::Range(..) => return Err(OpRefused::Invalid("A move takes one track")),
    };
    Ok(Done {
        outcome: Moved { to: used },
        settle: Settle::QueueMessages,
        connected: true,
    })
}

/// Drop everything behind the playing track.
pub async fn clear(cx: &OpCx) -> Result<Done<Cleared>, OpRefused> {
    let mut g = begin(cx).await?;
    if !cx.data.slots.available() {
        return clear_on(&g).await;
    }
    // Refused before anything is saved.
    if g.queue().len() <= 1 {
        return Err(OpRefused::QueueEmpty);
    }
    // A shelf is held before a lease: let go while they are saved.
    drop(g);
    let how = door::emptied_by(&cx.actor);
    let actor = cx.actor.clone();
    let saved = door::empty(&cx.data, cx.guild_id, how, Playing::Finishes, actor).await;
    g = begin(cx).await?;
    clear_saved_on(&g, &saved, cx.actor.user()).await
}

/// [`clear_on`] once [`door::empty`] has saved what it saves.
#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
async fn clear_saved_on(
    g: &QueueGuard,
    saved: &Saved,
    member: Option<UserId>,
) -> Result<Done<Cleared>, OpRefused> {
    // A front still loading is not playing, so a clearer's own goes with the
    // rest of their queue.
    let theirs = g.queue().entries().first().is_some_and(|front| {
        front.pending && front.standing == Standing::Own && front.requester_id() == member
    });
    let removed = clear_from_saved(g, usize::from(!theirs), saved).await;
    Ok(Done {
        outcome: Cleared {
            removed,
            saved: saved.people,
        },
        settle: Settle::QueueMessages,
        connected: true,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "music::ops is where these are orchestrated"
)]
pub(crate) async fn clear_on(g: &QueueGuard) -> Result<Done<Cleared>, OpRefused> {
    let len = g.queue().len();
    if len <= 1 {
        return Err(OpRefused::QueueEmpty);
    }
    clear_from(g, 1).await;
    Ok(Done {
        outcome: Cleared {
            removed: len - 1,
            saved: 0,
        },
        settle: Settle::QueueMessages,
        connected: true,
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::music::{
        audit::{Action, AuditEvent},
        ops::test_support::*,
        play_order::PlayMode,
        player::PlaySource,
        queue::{enqueue_track_back, new_track},
        view::Requester,
        MusicData,
    };
    use serenity::all::UserId;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn remove_by_index_and_range() {
        let (data, ids, mut rx) = queue_of(5).await;
        let g = guard(&data).await;
        let d = remove_on(&g, Target::Index(2)).await.unwrap();
        assert_eq!(
            (d.outcome().first.id, d.outcome().count, d.settle().clone()),
            (ids[2], 1, Settle::QueueMessages)
        );
        assert_eq!(d.outcome().first.title.as_deref(), Some("t2"));
        assert_eq!(ids_of(&data).await, vec![ids[0], ids[1], ids[3], ids[4]]);
        let _ = remove_on(&g, Target::Range(1, 2)).await.unwrap();
        assert_eq!(ids_of(&data).await, vec![ids[0], ids[4]]);
        assert_eq!(recorded(&mut rx).len(), 3);
    }

    #[tokio::test]
    async fn remove_by_id_refuses_the_playing_track_and_unknown_ids() {
        let (data, ids, _) = queue_of(3).await;
        let g = guard(&data).await;
        assert!(matches!(
            remove_on(&g, Target::Id(ids[0])).await,
            Err(OpRefused::NowPlaying)
        ));
        assert!(matches!(
            remove_on(&g, Target::Id(uuid::Uuid::from_u128(7))).await,
            Err(OpRefused::Absent)
        ));
        let _ = remove_on(&g, Target::Id(ids[2])).await.unwrap();
        assert_eq!(ids_of(&data).await, vec![ids[0], ids[1]]);
    }

    /// Round robin over storage `a0 b1 c1 b2`, Bob's two in two blocks and
    /// `a0` playing: it plays `a0 b1 c1 b2`, and `b2 c1` once `b1` is gone.
    async fn three_turns() -> (MusicData, Vec<uuid::Uuid>, mpsc::Receiver<AuditEvent>) {
        let (tx, mut rx) = mpsc::channel(256);
        let data = MusicData {
            audit_tx: Some(tx),
            ..test_music_data()
        };
        data.queues.get(GUILD).set_mode(PlayMode::RoundRobin);
        let g = guard(&data).await;
        let mut ids = Vec::new();
        for (title, who) in [("a0", 100), ("b1", 200), ("c1", 300), ("b2", 200)] {
            let track = new_track(
                PlaySource::url(format!("https://example.invalid/{title}")),
                Some(titled(title)),
                Some(UserId::new(who)),
            );
            let added_on = turn(Requester::User(UserId::new(who)));
            ids.push(enqueue_track_back(&g, &added_on, track).await.id);
        }
        drop(g);
        while rx.try_recv().is_ok() {}
        assert_eq!(ids_of(&data).await, ids);
        (data, ids, rx)
    }

    #[tokio::test]
    async fn a_range_removes_the_songs_at_those_numbers_in_round_robin() {
        for locked in [false, true] {
            let (data, ids, mut rx) = three_turns().await;
            if locked {
                data.queues
                    .get(GUILD)
                    .set_standing(ids[3], Standing::Image { locked: true });
            }
            let g = guard(&data).await;
            let d = remove_on(&g, Target::Range(1, 2)).await.unwrap();
            assert_eq!((d.outcome().first.id, d.outcome().count), (ids[1], 2));
            assert_eq!(ids_of(&data).await, [ids[0], ids[3]], "locked: {locked}");
            // Each with the number it had when it went.
            let actions = recorded(&mut rx);
            let removed: Vec<(Option<&str>, usize)> = actions
                .iter()
                .map(|a| match a {
                    Action::Remove { track, index } => (track.title.as_deref(), *index),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(removed, [(Some("b1"), 1), (Some("c1"), 2)]);
        }
    }

    #[tokio::test]
    async fn a_range_holding_a_locked_song_removes_nothing() {
        let (data, ids, mut rx) = three_turns().await;
        data.queues
            .get(GUILD)
            .set_standing(ids[2], Standing::Image { locked: true });
        let g = guard(&data).await;
        assert!(matches!(
            remove_on(&g, Target::Range(1, 3)).await,
            Err(OpRefused::Locked { .. })
        ));
        assert_eq!(ids_of(&data).await, ids);
        assert!(recorded(&mut rx).is_empty());
    }

    /// Only with a lock does the count say how many were shuffled.
    #[tokio::test]
    async fn a_shuffle_counts_what_locked_songs_leave_it() {
        let lock = Standing::Image { locked: true };
        for (mode, locks, want) in [
            (PlayMode::Linear, &[][..], 3),
            (PlayMode::Linear, &[1][..], 2),
            (PlayMode::Linear, &[1, 2][..], 0),
            // Every song is its own block, so round robin moves none.
            (PlayMode::RoundRobin, &[][..], 3),
            (PlayMode::RoundRobin, &[1][..], 0),
        ] {
            let (data, ids, _rx) = three_turns().await;
            data.queues.get(GUILD).set_mode(mode);
            for &at in locks {
                data.queues.get(GUILD).set_standing(ids[at], lock);
            }
            let g = guard(&data).await;
            let d = shuffle_on(&g).await.unwrap();
            assert_eq!(d.outcome().count, want, "{mode} {locks:?}");
        }
    }

    #[tokio::test]
    async fn remove_keeps_its_old_refusals() {
        let (data, _, _) = queue_of(1).await;
        let g = guard(&data).await;
        assert!(matches!(
            remove_on(&g, Target::Index(1)).await,
            Err(OpRefused::QueueEmpty)
        ));
        let (data, _, _) = queue_of(3).await;
        let g = guard(&data).await;
        assert!(matches!(
            remove_on(&g, Target::Index(3)).await,
            Err(OpRefused::OutOfRange {
                what: "index",
                got: 3,
                min: 1,
                max: 3
            })
        ));
    }

    #[test]
    fn the_removed_embed_is_byte_stable() {
        let first = TrackSummary {
            id: uuid::Uuid::nil(),
            title: Some("t".into()),
            artist: None,
            url: Some("https://x.test/a".into()),
            duration: None,
            requester: None,
            pending: false,
        };
        assert_eq!(
            serde_json::to_string(&crack_common::discord::embed(&removed_embed(
                &first,
                Some("https://i.ytimg.com/a.jpg")
            )))
            .unwrap(),
            r#"{"type":"rich","thumbnail":{"url":"https://i.ytimg.com/a.jpg","description":null},"fields":[{"name":"❌ Removed from queue","value":"[**t**](https://x.test/a)","inline":false}]}"#
        );
        assert_eq!(
            serde_json::to_string(&crack_common::discord::embed(&removed_embed(&first, None)))
                .unwrap(),
            r#"{"type":"rich","fields":[{"name":"❌ Removed from queue","value":"[**t**](https://x.test/a)","inline":false}]}"#
        );
    }

    #[test]
    fn the_removed_embed_survives_missing_metadata() {
        let blank = TrackSummary {
            id: uuid::Uuid::nil(),
            title: None,
            artist: None,
            url: None,
            duration: None,
            requester: None,
            pending: false,
        };
        let _ = removed_embed(&blank, None);
    }

    fn removed_field(title: Option<&str>, url: Option<&str>) -> String {
        let first = TrackSummary {
            id: uuid::Uuid::nil(),
            title: title.map(str::to_owned),
            artist: None,
            url: url.map(str::to_owned),
            duration: None,
            requester: None,
            pending: false,
        };
        let json = serde_json::to_value(crack_common::discord::embed(&removed_embed(&first, None)))
            .unwrap();
        json["fields"][0]["value"].as_str().unwrap().to_owned()
    }

    #[test]
    fn the_removed_embed_thumbnail_is_set_only_from_a_web_url() {
        let first = TrackSummary {
            id: uuid::Uuid::nil(),
            title: Some("t".into()),
            artist: None,
            url: None,
            duration: None,
            requester: None,
            pending: false,
        };
        for (thumbnail, want) in [
            (
                Some("https://i.ytimg.com/a.jpg"),
                Some("https://i.ytimg.com/a.jpg"),
            ),
            (Some(""), None),
            (Some("/vi/x/hq.jpg"), None),
            (None, None),
        ] {
            let json = serde_json::to_value(crack_common::discord::embed(&removed_embed(
                &first, thumbnail,
            )))
            .unwrap();
            assert_eq!(
                json.get("thumbnail").and_then(|t| t["url"].as_str()),
                want,
                "{thumbnail:?}"
            );
        }
    }

    #[test]
    fn the_removed_embed_names_an_untitled_track_untitled() {
        assert_eq!(removed_field(None, None), "**(untitled)**");
        assert_eq!(removed_field(Some("  "), None), "**(untitled)**");
    }

    #[test]
    fn the_removed_embed_links_a_titled_http_track() {
        assert_eq!(
            removed_field(Some("t"), Some("https://x.test/a")),
            "[**t**](https://x.test/a)"
        );
        assert_eq!(removed_field(Some("t"), None), "**t**");
    }

    #[tokio::test]
    async fn shuffle_keeps_the_playing_track_and_the_set() {
        let (data, ids, mut rx) = queue_of(6).await;
        let g = guard(&data).await;
        let d = shuffle_on(&g).await.unwrap();
        let after = ids_of(&data).await;
        assert_eq!(after[0], ids[0]);
        let mut sorted = after.clone();
        sorted.sort();
        let mut want = ids.clone();
        want.sort();
        assert_eq!(sorted, want);
        assert_eq!(
            (d.outcome().count, d.settle().clone()),
            (5, Settle::QueueMessages)
        );
        assert!(matches!(
            recorded(&mut rx).as_slice(),
            [Action::Shuffle { count: 5 }]
        ));
    }

    #[tokio::test]
    async fn move_by_index_and_by_id() {
        let (data, ids, _) = queue_of(4).await;
        let g = guard(&data).await;
        let d = move_on(&g, Target::Index(3), 1).await.unwrap();
        assert_eq!(
            (d.outcome().to, d.settle().clone()),
            (1, Settle::QueueMessages)
        );
        assert_eq!(ids_of(&data).await, vec![ids[0], ids[3], ids[1], ids[2]]);
        let d = move_on(&g, Target::Id(ids[1]), 99).await.unwrap();
        assert_eq!(d.outcome().to, 2);
        assert_eq!(ids_of(&data).await, vec![ids[0], ids[3], ids[2], ids[1]]);
        assert!(matches!(
            move_on(&g, Target::Index(0), 1).await,
            Err(OpRefused::Invalid("Index for `at` out of bounds"))
        ));
        assert!(matches!(
            move_on(&g, Target::Id(ids[0]), 1).await,
            Err(OpRefused::NowPlaying)
        ));
        assert!(matches!(
            move_on(&g, Target::Id(uuid::Uuid::from_u128(7)), 1).await,
            Err(OpRefused::Absent)
        ));
    }

    #[tokio::test]
    async fn clear_keeps_only_the_playing_track() {
        let (data, ids, _) = queue_of(4).await;
        let g = guard(&data).await;
        let d = clear_on(&g).await.unwrap();
        assert_eq!(d.outcome().removed, 3);
        assert_eq!(ids_of(&data).await, vec![ids[0]]);
        let (data, _, _) = queue_of(1).await;
        let g = guard(&data).await;
        assert!(matches!(clear_on(&g).await, Err(OpRefused::QueueEmpty)));
    }
}
