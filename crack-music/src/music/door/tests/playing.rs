//! The song that is playing goes along with its owner's queue.

use super::{actor, entries, link, shelf, titles, world, world_with, ANN, BOB, HERE, THERE};
use crate::music::{
    audit::{Actor, BotReason},
    disconnect::disconnect,
    door::{self, Brought},
    mine::{self, Saved},
    moves,
    ops::{self, test_support::*},
    play_order::PlayMode,
    player::PlaySource,
    policy::Sticky,
    queue::{self, new_track},
    shelf::{Whereabouts, QUEUE_LIMIT},
    view::{Requester, Standing},
    MusicData,
};
use serenity::all::{GuildId, UserId};
use songbird::input::AuxMetadata;
use std::time::Duration;

const fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A song of 200 s, added by `who` in `guild`.
pub(super) async fn song_at_url(
    data: &MusicData,
    who: UserId,
    guild: GuildId,
    name: &str,
    url: String,
) {
    let meta = AuxMetadata {
        duration: Some(secs(200)),
        ..titled(name)
    };
    let track = new_track(PlaySource::url(url), Some(meta), Some(who));
    door::adding(data, who, guild, actor(), async |guard, turn| {
        queue::enqueue_track_back(guard, turn, track).await;
        Ok(())
    })
    .await
    .expect("added");
}

async fn song(data: &MusicData, who: UserId, guild: GuildId, name: &str) {
    song_at_url(data, who, guild, name, link(name)).await;
}

/// Move what plays in `guild` to `to` seconds in.
async fn seek(data: &MusicData, guild: GuildId, to: u64) {
    let queue = data.queues.get(guild);
    let id = queue.current().expect("something plays").id;
    queue.seek(id, secs(to), None).await;
}

/// The title of what plays in `guild`, and how far in.
fn playing(data: &MusicData, guild: GuildId) -> Option<(String, u64)> {
    let queue = data.queues.existing(guild)?;
    let (id, at) = queue.position()?;
    let entry = queue.entries().into_iter().find(|e| e.id == id)?;
    Some((entry.title()?.to_owned(), at.as_secs()))
}

fn at(name: &str, secs: u64) -> Option<(String, u64)> {
    Some((name.to_owned(), secs))
}

/// The songs parked in `who`'s queues, each with the second it starts at.
async fn places(data: &MusicData, who: UserId) -> Vec<(String, u64)> {
    let slot = data.slots.open(who).await.expect("opens");
    slot.queues()
        .filter_map(|q| match &q.at {
            Whereabouts::Parked { songs, .. } => Some(songs),
            Whereabouts::Active { .. } => None,
        })
        .flatten()
        .map(|s| {
            let title = s.metadata().title.expect("titled");
            (title, s.at.unwrap_or_default().as_secs())
        })
        .collect()
}

fn places_of(names: &[(&str, u64)]) -> Vec<(String, u64)> {
    names.iter().map(|(n, at)| ((*n).to_owned(), *at)).collect()
}

/// Ann's `a0` playing 60 s in, then Bob's `b0` and her `a1`.
async fn ann_playing(data: &MusicData) {
    song(data, ANN, HERE, "a0").await;
    song(data, BOB, HERE, "b0").await;
    song(data, ANN, HERE, "a1").await;
    seek(data, HERE, 60).await;
}

#[tokio::test]
async fn a_move_takes_the_playing_song_to_where_it_was() {
    for mode in [PlayMode::Linear, PlayMode::RoundRobin] {
        let (data, _) = world();
        data.queues.get(HERE).set_mode(mode);
        ann_playing(&data).await;
        let brought = door::bring(&data, ANN, THERE, actor()).await.unwrap();
        assert_eq!(
            brought,
            Brought::Songs {
                count: 2,
                stayed: 0
            }
        );
        assert_eq!(playing(&data, HERE), at("b0", 0), "{mode}");
        assert_eq!(titles(&data, HERE), ["b0"]);
        assert_eq!(playing(&data, THERE), at("a0", 57), "{mode}");
        assert_eq!(titles(&data, THERE), ["a0", "a1"]);
    }
}

#[tokio::test]
async fn where_the_room_is_playing_it_waits_its_turn() {
    let (data, _) = world();
    ann_playing(&data).await;
    song(&data, UserId::new(300), THERE, "x").await;
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(titles(&data, THERE), ["x", "a0", "a1"]);
    let places: Vec<_> = entries(&data, THERE).iter().map(|e| e.start_at).collect();
    assert_eq!(places, [None, Some(secs(57)), None]);
}

#[tokio::test]
async fn a_song_with_seconds_left_stays_and_one_barely_started_is_from_the_top() {
    for (into, there, here) in [(195, "a1", "a0"), (4, "a0", "b0")] {
        let (data, _) = world();
        ann_playing(&data).await;
        seek(&data, HERE, into).await;
        door::bring(&data, ANN, THERE, actor()).await.unwrap();
        assert_eq!(playing(&data, THERE), at(there, 0));
        assert_eq!(playing(&data, HERE).map(|p| p.0).as_deref(), Some(here));
    }
}

#[tokio::test]
async fn a_queue_whose_only_song_is_playing_moves_with_it() {
    let (data, _) = world();
    song(&data, ANN, HERE, "a0").await;
    seek(&data, HERE, 60).await;
    assert_eq!(
        door::nothing_to_bring(&data, ANN, THERE).await.unwrap(),
        None
    );
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(playing(&data, HERE), None, "nothing next");
    assert_eq!(playing(&data, THERE), at("a0", 57));
}

#[tokio::test]
async fn saving_takes_the_playing_song_first_with_its_place() {
    let (data, _) = world();
    ann_playing(&data).await;
    let saved = mine::save(&data, ANN, actor()).await.unwrap();
    let Saved::Now { moved, .. } = saved else {
        panic!("{saved:?}");
    };
    assert_eq!(moved.songs, 2);
    assert_eq!(
        places(&data, ANN).await,
        places_of(&[("a0", 57), ("a1", 0)])
    );
    assert_eq!(playing(&data, HERE), at("b0", 0));
}

/// `/stop`, `/leave` and a kick, by somebody else: the playing song is saved
/// first, where it was. By its owner: it goes with their queue.
#[tokio::test]
async fn a_room_that_ends_saves_the_playing_song_with_its_place() {
    for how in ["stop", "leave", "kick"] {
        for member in [BOB, ANN] {
            if how == "kick" && member == ANN {
                continue;
            }
            let (data, _) = world();
            ann_playing(&data).await;
            let cx = ops::OpCx {
                data: data.clone(),
                guild_id: HERE,
                actor: Actor::web(member, "test"),
                ..cx_offline()
            };
            match how {
                "stop" => drop(ops::stop(&cx).await.expect("stopped")),
                "leave" => drop(ops::leave(&cx).await.expect("left")),
                _ => {
                    let by = Actor::bot(BotReason::Kicked);
                    disconnect(&data, HERE, by).await.expect("left");
                },
            }
            let kept = if member == ANN {
                Vec::new()
            } else {
                places_of(&[("a0", 57), ("a1", 0)])
            };
            assert_eq!(places(&data, ANN).await, kept, "{how} by {member}");
            assert!(entries(&data, HERE).is_empty());
        }
    }
}

/// The bot is kicked while a paused song plays.
#[tokio::test]
async fn a_song_paused_for_long_is_saved_where_it_was_paused() {
    let (data, _) = world();
    ann_playing(&data).await;
    data.queues.get(HERE).set_paused(true);
    tokio::time::pause();
    tokio::time::advance(secs(3600)).await;
    disconnect(&data, HERE, Actor::bot(BotReason::Kicked))
        .await
        .expect("left");
    assert_eq!(
        places(&data, ANN).await,
        places_of(&[("a0", 57), ("a1", 0)])
    );
}

#[tokio::test]
async fn somebody_elses_a_bought_and_an_uploaded_playing_song_stay() {
    for kind in ["other", "bought", "upload"] {
        let (data, _) = world();
        match kind {
            "other" => song(&data, BOB, HERE, "first").await,
            "bought" => {
                let guard = super::super::super::ops::test_support::guard(&data).await;
                drop(guard);
                let guard = data
                    .lock_queue(HERE, crate::music::PlaybackOwner::Free, actor())
                    .await
                    .unwrap();
                let track = new_track(
                    PlaySource::url(link("first")),
                    Some(titled("first")),
                    Some(ANN),
                );
                let turn = crate::music::turn::Turn::bought(ANN);
                queue::enqueue_track_back(&guard, &turn, track).await;
            },
            _ => {
                let url = "https://cdn.discordapp.com/attachments/1/2/u.mp3".to_owned();
                song_at_url(&data, ANN, HERE, "first", url).await;
            },
        }
        song(&data, ANN, HERE, "a1").await;
        seek(&data, HERE, 60).await;
        door::bring(&data, ANN, THERE, actor()).await.unwrap();
        assert_eq!(playing(&data, HERE), at("first", 60), "{kind}");
        assert_eq!(titles(&data, THERE), ["a1"], "{kind}");
    }
}

/// With a copy left behind, the room's copy plays on. Brought back, the queue
/// makes it its owner's again, and the room doesn't hear it twice.
#[tokio::test]
async fn an_image_plays_on_and_becomes_the_owners_again() {
    let (data, _) = world_with(QUEUE_LIMIT, Sticky::Always);
    ann_playing(&data).await;
    let first = data.queues.get(HERE).current().expect("a0").id;
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(playing(&data, HERE), at("a0", 60));
    let image = Standing::Image { locked: false };
    assert_eq!(entries(&data, HERE)[0].standing, image);
    assert_eq!(playing(&data, THERE), at("a0", 57));

    door::bring(&data, ANN, HERE, actor()).await.unwrap();
    assert_eq!(titles(&data, HERE), ["a0", "b0", "a1"]);
    let current = entries(&data, HERE)[0].clone();
    assert_eq!((current.id, current.standing), (first, Standing::Own));
    assert_eq!(current.requester, Some(Requester::User(ANN)));
    assert_eq!(playing(&data, HERE), at("a0", 60));
}

/// Back and forth: the song is never lost, and each move costs 3 s at most.
#[tokio::test]
async fn moving_back_and_forth_costs_three_seconds_a_move() {
    let (data, _) = world();
    song(&data, ANN, HERE, "a0").await;
    seek(&data, HERE, 60).await;
    for (to, at_now) in [(THERE, 57), (HERE, 54), (THERE, 51), (HERE, 48)] {
        door::bring(&data, ANN, to, actor()).await.unwrap();
        assert_eq!(playing(&data, to), at("a0", at_now));
    }
}

/// The next song was ready ahead, and the one playing leaves.
#[tokio::test]
async fn the_prepared_next_song_starts_when_the_playing_one_is_taken() {
    let (data, _) = world();
    ann_playing(&data).await;
    let next = entries(&data, HERE)[1].id;
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    data.queues.get(HERE).settled().await;
    let current = data.queues.get(HERE).position().expect("plays").0;
    assert_eq!(current, next);
}

/// Another's `/clear` lets the song finish. Its owner can still take it, with
/// the rest, to another server.
#[tokio::test]
async fn after_clear_the_finishing_song_can_still_be_fetched() {
    for sticky in [Sticky::Off, Sticky::Always] {
        let (data, _) = world_with(QUEUE_LIMIT, sticky);
        ann_playing(&data).await;
        let cx = ops::OpCx {
            data: data.clone(),
            guild_id: HERE,
            actor: Actor::web(BOB, "test"),
            ..cx_offline()
        };
        drop(ops::clear(&cx).await.expect("cleared"));
        assert_eq!(playing(&data, HERE), at("a0", 60));
        assert_eq!(places(&data, ANN).await, places_of(&[("a1", 0)]));
        seek(&data, HERE, 90).await;
        door::bring(&data, ANN, THERE, actor()).await.unwrap();
        assert_eq!(playing(&data, THERE), at("a0", 87), "{sticky:?}");
        assert_eq!(titles(&data, THERE), ["a0", "a1"]);
        // An emptied room leaves no image, whatever the setting.
        assert_eq!(playing(&data, HERE), None, "{sticky:?}");
    }
}

#[tokio::test]
async fn a_finishing_song_that_ended_is_not_fetched() {
    let (data, _) = world();
    song(&data, ANN, HERE, "a0").await;
    seek(&data, HERE, 60).await;
    let cx = ops::OpCx {
        data: data.clone(),
        guild_id: HERE,
        actor: Actor::web(BOB, "test"),
        ..cx_offline()
    };
    // Nothing waiting: `/clear` needs something behind the current song.
    song(&data, BOB, HERE, "b0").await;
    drop(ops::clear(&cx).await.expect("cleared"));
    assert_eq!(shelf(&data, ANN).await, [super::kept(None, &[])]);
    let id = data.queues.get(HERE).position().expect("plays").0;
    data.queues.fake_player(HERE).finish(id, secs(200));
    data.queues.get(HERE).settled().await;
    let brought = door::bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(brought, Brought::Nothing);
    assert!(shelf(&data, ANN).await.is_empty());
    assert!(entries(&data, THERE).is_empty());
}

#[tokio::test]
async fn moves_load_fetches_the_finishing_song_too() {
    let (data, _) = world();
    ann_playing(&data).await;
    let cx = ops::OpCx {
        data: data.clone(),
        guild_id: HERE,
        actor: Actor::web(BOB, "test"),
        ..cx_offline()
    };
    drop(ops::clear(&cx).await.expect("cleared"));
    let mut slot = data.slots.open(ANN).await.unwrap();
    let put = moves::load(&data, &mut slot, actor(), THERE).await.unwrap();
    assert_eq!(put.ready, 2);
    drop(slot);
    assert_eq!(titles(&data, THERE), ["a0", "a1"]);
}

/// Back in the room after a `/clear`, before the song ends and after.
#[tokio::test]
async fn after_clear_the_queue_brought_back_keeps_or_drops_the_song() {
    for ended in [false, true] {
        let (data, _) = world();
        ann_playing(&data).await;
        let cx = ops::OpCx {
            data: data.clone(),
            guild_id: HERE,
            actor: Actor::web(BOB, "test"),
            ..cx_offline()
        };
        drop(ops::clear(&cx).await.expect("cleared"));
        let first = data.queues.get(HERE).position().expect("plays").0;
        if ended {
            data.queues.fake_player(HERE).finish(first, secs(200));
            data.queues.get(HERE).settled().await;
        }
        door::bring(&data, ANN, HERE, actor()).await.unwrap();
        if ended {
            assert_eq!(titles(&data, HERE), ["a1"]);
        } else {
            assert_eq!(titles(&data, HERE), ["a0", "a1"]);
            assert_eq!(playing(&data, HERE), at("a0", 60));
            assert_eq!(entries(&data, HERE)[0].id, first);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_song_on_repeat_picks_up_from_where_this_round_is() {
    let (data, _) = world();
    song(&data, ANN, HERE, "a0").await;
    let queue = data.queues.get(HERE);
    let id = queue.current().expect("a0").id;
    data.queues.fake_player(HERE).playable(id);
    queue.settled().await;
    assert!(queue.set_looping(true));
    tokio::time::advance(secs(450)).await;
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    assert_eq!(playing(&data, THERE), at("a0", 47));
}

/// What the queue's listeners were told of the songs that ended.
#[derive(Default)]
struct Heard(std::sync::Mutex<Vec<(bool, Option<UserId>)>>);

#[async_trait::async_trait]
impl crate::music::playing::QueueListener for Heard {
    async fn tracks_ended(&self, ended: &[crate::music::view::TrackEnded]) {
        let told = ended.iter().map(|e| (e.moved, e.skipped_by));
        self.0.lock().unwrap().extend(told);
    }
    async fn ran_dry(&self) {}
}

/// The room is told the song ended, that it was taken, and no skip is written.
#[tokio::test]
async fn a_song_taken_away_is_told_as_moved_and_not_as_skipped() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let (data, _) = world();
    let data = MusicData {
        audit_tx: Some(tx),
        ..data
    };
    ann_playing(&data).await;
    let heard = std::sync::Arc::new(Heard::default());
    let queue = data.queues.get(HERE);
    queue.add_listener(heard.clone());
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    queue.settled().await;
    assert_eq!(*heard.0.lock().unwrap(), [(true, None)]);
    let actions: Vec<_> = recorded(&mut rx);
    assert!(!actions
        .iter()
        .any(|a| matches!(a, crate::music::audit::Action::Skip { .. })));
}

/// A move dropped while it waits for the target, after the finishing song was
/// fetched: the song is on the shelf and nowhere else.
#[tokio::test]
async fn a_move_dropped_after_fetching_leaves_the_song_on_the_shelf() {
    let (data, _) = world();
    ann_playing(&data).await;
    let cx = ops::OpCx {
        data: data.clone(),
        guild_id: HERE,
        actor: Actor::web(BOB, "test"),
        ..cx_offline()
    };
    drop(ops::clear(&cx).await.expect("cleared"));
    let there = data
        .lock_queue(THERE, crate::music::PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let mut slot = data.slots.open(ANN).await.unwrap();
    let load = moves::load(&data, &mut slot, actor(), THERE);
    let waited = tokio::time::timeout(Duration::from_millis(100), load).await;
    assert!(waited.is_err(), "it did not wait for the lease");
    drop((slot, there));
    assert!(entries(&data, HERE).is_empty());
    assert!(entries(&data, THERE).is_empty());
    assert_eq!(
        places(&data, ANN).await,
        places_of(&[("a0", 57), ("a1", 0)])
    );
    assert_eq!(shelf(&data, ANN).await.len(), 1);
}

/// Saving an ending room takes the playing song last, so that nobody's waiting
/// song is started on the way.
#[tokio::test]
async fn a_room_that_ends_starts_nothing_on_the_way() {
    let (data, _) = world();
    ann_playing(&data).await;
    let queue = data.queues.get(HERE);
    queue.settled().await;
    let player = data.queues.fake_player(HERE);
    player.clear_calls();
    let cx = ops::OpCx {
        data: data.clone(),
        guild_id: HERE,
        actor: Actor::web(UserId::new(300), "test"),
        ..cx_offline()
    };
    drop(ops::stop(&cx).await.expect("stopped"));
    queue.settled().await;
    let started = player
        .calls()
        .iter()
        .any(|c| matches!(c, crate::music::player::FakeCall::Play { .. }));
    assert!(!started, "{:?}", player.calls());
    assert_eq!(places(&data, BOB).await, places_of(&[("b0", 0)]));
}

/// Another's `/clear`: what plays in `HERE` is left to finish.
async fn cleared_by_bob(data: &MusicData) {
    let cx = by(data, BOB);
    drop(ops::clear(&cx).await.expect("cleared"));
}

fn by(data: &MusicData, who: UserId) -> ops::OpCx {
    ops::OpCx {
        data: data.clone(),
        guild_id: HERE,
        actor: Actor::web(who, "test"),
        ..cx_offline()
    }
}

/// A song on repeat has no end, however near it looks.
#[tokio::test]
async fn a_song_on_repeat_goes_along_in_its_last_seconds_from_the_top() {
    for how in ["pull", "kick", "fetch", "only"] {
        let (data, _) = world();
        match how {
            "only" => song(&data, ANN, HERE, "a0").await,
            _ => ann_playing(&data).await,
        }
        if how == "fetch" {
            cleared_by_bob(&data).await;
        }
        assert!(data.queues.get(HERE).set_looping(true));
        seek(&data, HERE, 195).await;
        if how == "kick" {
            let by = Actor::bot(BotReason::Kicked);
            disconnect(&data, HERE, by).await.expect("left");
            let kept = places_of(&[("a0", 0), ("a1", 0)]);
            assert_eq!(places(&data, ANN).await, kept);
            continue;
        }
        door::bring(&data, ANN, THERE, actor()).await.unwrap();
        assert_eq!(playing(&data, THERE), at("a0", 0), "{how}");
        assert_eq!(shelf(&data, ANN).await.len(), 1, "{how}");
    }
}

/// Ann's `a0` finishing in a room paused over Bob's `b0`.
async fn finishing_in_the_room(data: &MusicData) {
    ann_playing(data).await;
    let mut slot = data.slots.open(ANN).await.unwrap();
    let finishes = crate::music::policy::Playing::Finishes;
    moves::park_from_server(data, &mut slot, actor(), None, finishes)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_paused_room_stays_paused_when_its_song_is_taken_away() {
    for how in ["pull", "save", "fetch"] {
        let (data, _) = world();
        match how {
            "fetch" => finishing_in_the_room(&data).await,
            _ => ann_playing(&data).await,
        }
        let queue = data.queues.get(HERE);
        assert!(queue.set_paused(true));
        let player = data.queues.fake_player(HERE);
        queue.settled().await;
        player.clear_calls();
        match how {
            "save" => drop(mine::save(&data, ANN, actor()).await.unwrap()),
            _ => drop(door::bring(&data, ANN, THERE, actor()).await.unwrap()),
        }
        queue.settled().await;
        assert_eq!(
            queue.current().and_then(|e| e.title().map(str::to_owned)),
            Some("b0".into())
        );
        assert!(queue.paused(), "{how}");
        let calls = player.calls();
        let pause = crate::music::player::FakeCall::Pause;
        assert!(calls.contains(&pause), "{how}: {calls:?}");
        assert!(queue.set_paused(false));
        queue.settled().await;
        assert!(!queue.paused());
        assert!(player
            .calls()
            .contains(&crate::music::player::FakeCall::Resume));
    }
}

/// A skip is not a taking away, and a room left with nothing forgets its pause.
#[tokio::test]
async fn a_skip_and_an_emptied_room_leave_no_pause_behind() {
    let (data, _) = world();
    ann_playing(&data).await;
    let queue = data.queues.get(HERE);
    queue.set_paused(true);
    queue.skip_current(Some(BOB));
    assert!(!queue.paused(), "a skip starts the next one playing");

    let (data, _) = world();
    song(&data, ANN, HERE, "a0").await;
    data.queues.get(HERE).set_paused(true);
    door::bring(&data, ANN, THERE, actor()).await.unwrap();
    song(&data, BOB, HERE, "b0").await;
    assert!(!data.queues.get(HERE).paused(), "it starts playing");
}

/// Behind `a0`, `b0` and `a1`: what nobody saves, and would start if let.
async fn autoplays_pick(data: &MusicData) {
    let guard = data
        .lock_queue(HERE, crate::music::PlaybackOwner::Free, actor())
        .await
        .unwrap();
    let track = new_track(PlaySource::url(link("x")), Some(titled("x")), None);
    let turn = crate::music::ops::test_support::turn(Requester::Auto);
    queue::enqueue_track_back(&guard, &turn, track).await;
}

fn plays_and_stops(calls: &[crate::music::player::FakeCall]) -> (usize, usize) {
    use crate::music::player::FakeCall;
    let count = |f: fn(&FakeCall) -> bool| calls.iter().filter(|c| f(c)).count();
    (
        count(|c| matches!(c, FakeCall::Play { .. })),
        count(|c| matches!(c, FakeCall::Stop(_))),
    )
}

/// `/stop` over a song that is being saved, or finishing for a queue that was:
/// the players hear one stop and no play.
#[tokio::test]
async fn a_stop_starts_no_other_song_on_the_way() {
    for finishing in [false, true] {
        let (data, _) = world();
        match finishing {
            true => finishing_in_the_room(&data).await,
            false => ann_playing(&data).await,
        }
        autoplays_pick(&data).await;
        let queue = data.queues.get(HERE);
        queue.settled().await;
        let player = data.queues.fake_player(HERE);
        player.clear_calls();
        let cx = by(&data, UserId::new(300));
        drop(ops::stop(&cx).await.expect("stopped"));
        queue.settled().await;
        assert_eq!(plays_and_stops(&player.calls()), (0, 1), "{finishing}");
        assert!(entries(&data, HERE).is_empty());
        let kept = places(&data, ANN).await;
        assert_eq!(kept, places_of(&[("a0", 57), ("a1", 0)]), "{finishing}");
    }
}

/// The stop that was to follow is refused: the songs are saved, and the room
/// goes on once it is known.
#[tokio::test]
async fn a_room_saved_but_not_stopped_goes_on() {
    let (data, _) = world();
    ann_playing(&data).await;
    autoplays_pick(&data).await;
    let queue = data.queues.get(HERE);
    queue.settled().await;
    let player = data.queues.fake_player(HERE);
    player.clear_calls();
    let how = crate::music::policy::Emptied::ByItself;
    let saves = crate::music::policy::Playing::Saved;
    let saved = door::empty(&data, HERE, how, saves, actor()).await;
    queue.settled().await;
    assert_eq!(plays_and_stops(&player.calls()), (0, 1), "nothing yet");
    drop(saved);
    queue.settled().await;
    assert_eq!(titles(&data, HERE), ["x"]);
    assert_eq!(plays_and_stops(&player.calls()), (1, 1));
    let kept = places(&data, ANN).await;
    assert_eq!(kept, places_of(&[("a0", 57), ("a1", 0)]));
}

/// The bot is kicked between the two looks `settle` takes, whichever comes
/// first.
#[tokio::test]
async fn a_kick_between_two_looks_loses_nothing() {
    for finishing in [false, true] {
        for looks in 1..=2 {
            let (data, _) = world();
            match finishing {
                true => finishing_in_the_room(&data).await,
                false => ann_playing(&data).await,
            }
            {
                let mut slot = data.slots.open(ANN).await.unwrap();
                let kicked = data.clone();
                data.queues.after_looks(looks, move || {
                    let by = Actor::bot(BotReason::Kicked);
                    let _ = door::leave(&kicked, HERE, &by, None);
                });
                if door::settle(&data, &mut slot) {
                    slot.keep();
                }
            }
            data.queues.after_looks(0, || {});
            // The kick's own task sees to what was held.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let kept = places(&data, ANN).await;
            let want = places_of(&[("a0", 57), ("a1", 0)]);
            assert_eq!(kept, want, "{finishing}, after look {looks}");
        }
    }
}

/// A planned restart writes where the song is, not where it was last noted.
#[tokio::test]
async fn standing_down_stores_the_exact_place() {
    let (data, store) = world();
    ann_playing(&data).await;
    {
        let mut slot = data.slots.open(ANN).await.unwrap();
        door::settle(&data, &mut slot);
        slot.keep();
    }
    seek(&data, HERE, 70).await;
    crate::music::homecoming::stand_down(&data).await;
    let rows = store.stored(ANN);
    let first = rows[0].songs.first().expect("songs");
    assert_eq!(first.at, Some(secs(67)));
}

/// Round robin, with Bob's `b2` dragged among Ann's songs: how Bob's play then
/// hangs on hers being there. Behind `x`, which is nobody's.
async fn dragged_among_anothers(data: &MusicData) {
    data.queues.get(HERE).set_mode(PlayMode::RoundRobin);
    autoplays_pick(data).await;
    for name in ["a1", "a2", "a3"] {
        song(data, ANN, HERE, name).await;
    }
    for name in ["b1", "b2"] {
        song(data, BOB, HERE, name).await;
    }
    let from = titles(data, HERE).iter().position(|t| t == "b2");
    let to = titles(data, HERE).iter().position(|t| t == "a2");
    data.queues
        .get(HERE)
        .move_entry(from.expect("b2"), to.expect("a2"));
    assert_eq!(titles(data, HERE), ["x", "a1", "b1", "b2", "a2", "a3"]);
}

/// Everybody's songs are saved in the order the list had, though they leave it
/// one person after another.
#[tokio::test]
async fn a_room_that_ends_keeps_everyones_order() {
    for how in ["kick", "stop"] {
        let (data, _) = world();
        dragged_among_anothers(&data).await;
        match how {
            "stop" => {
                let cx = by(&data, UserId::new(300));
                drop(ops::stop(&cx).await.expect("stopped"));
            },
            _ => {
                let by = Actor::bot(BotReason::Kicked);
                disconnect(&data, HERE, by).await.expect("left");
            },
        }
        let kept = places(&data, BOB).await;
        assert_eq!(kept, places_of(&[("b1", 0), ("b2", 0)]), "{how}");
    }
}
