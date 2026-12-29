//! /gp's Discord glue against the messaging fakes: what each step of a game
//! sends, edits and gives up on. The game's rules are tested in `test.rs`.
use super::commands::gp_spawn_park_backstop;
use super::playback::{gp_after_close, gp_answer_component, gp_spawn_window_timer_secs};
use super::test_glue::{
    data, game, game_started_at, game_with, game_with_reveal, game_with_settings,
    playing_with_title, submit, A, B, G, NOW, TC,
};
use super::*;
use crate::messaging::messages::{GP_ABORTED, GP_GAME_OVER, GP_WINDOW_WARNING};
use crate::messaging::test_support::{FakePress, FakeTransport, Op, PressOp};
use crate::messaging::transport::TransportError;
use crate::music::PlaybackOwner;
use crate::Data;
use ::serenity::all::{MessageId, UserId};
use crack_gp::gp::test_support::rng;
use crack_music::music::view::{Requester, Standing};
use std::{sync::Arc, time::Duration};

fn playback(data: &Data, fake: &Arc<FakeTransport>) -> GpPlayback {
    GpPlayback {
        data: Arc::new(data.clone()),
        transport: fake.clone(),
        cache: None,
        guild_id: G,
    }
}

fn fail_sends(fake: &FakeTransport, n: usize) {
    let mut q = fake.send_failures.lock().unwrap();
    for _ in 0..n {
        q.push_back(TransportError::Other("503".into()));
    }
}

fn embed_title(fake: &FakeTransport, i: usize) -> String {
    let sent = fake.sent.lock().unwrap();
    let e =
        serde_json::to_value(crate::messaging::discord::first_embed(&sent[i]).expect("an embed"))
            .unwrap();
    e["title"].as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn a_round_opens_by_posting_its_prompt_and_recording_where() {
    let data = data();
    let opened = game_with(&data, &["first"]);
    let fake = Arc::new(FakeTransport::default());
    gp_open_round(&playback(&data, &fake), opened)
        .await
        .unwrap();
    assert_eq!(fake.ops(), vec![Op::Send(TC.get())]);
    assert!(fake.sent.lock().unwrap()[0].rows.is_empty());
    assert_eq!(
        game(&data).rounds[0].prompt_message,
        Some((TC, MessageId::new(1000)))
    );
}

#[tokio::test]
async fn a_prompt_that_fails_once_is_sent_again() {
    let data = data();
    let opened = game_with(&data, &["first"]);
    let fake = Arc::new(FakeTransport::default());
    fail_sends(&fake, 1);
    gp_open_round(&playback(&data, &fake), opened)
        .await
        .unwrap();
    assert_eq!(fake.ops(), vec![Op::Send(TC.get()), Op::Send(TC.get())]);
    assert!(data.gp_is_active(G));
    assert_eq!(
        game(&data).rounds[0].prompt_message,
        Some((TC, MessageId::new(1000)))
    );
}

#[tokio::test]
async fn a_prompt_that_fails_twice_ends_the_game_and_says_so() {
    let data = data();
    let opened = game_with(&data, &["first"]);
    let fake = Arc::new(FakeTransport::default());
    fail_sends(&fake, 2);
    gp_open_round(&playback(&data, &fake), opened)
        .await
        .unwrap();
    assert!(!data.gp_is_active(G), "the game is discarded");
    assert_eq!(fake.ops().len(), 3);
    assert_eq!(fake.texts().last().unwrap(), GP_ABORTED);
    assert!(
        fake.sent.lock().unwrap()[2].cards.is_empty(),
        "the abort is a line"
    );
}

#[tokio::test]
async fn the_close_edits_the_prompt_in_place() {
    let data = data();
    let opened = game_with(&data, &["first", "second"]);
    data.gp_set_prompt_message(G, 0, TC, MessageId::new(77))
        .unwrap();
    let closed = data
        .gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .unwrap();
    let fake = Arc::new(FakeTransport::default());
    gp_after_close(playback(&data, &fake), closed)
        .await
        .unwrap();
    // Nobody submitted, so the next round opens straight away.
    assert_eq!(fake.ops(), vec![Op::Edit(TC.get(), 77), Op::Send(TC.get())]);
}

/// Whoever sent no song hears about it before the next song or prompt.
#[tokio::test]
async fn the_close_says_who_is_out() {
    let data = data();
    game_with(&data, &["first", "second", "third"]);
    for user in [A, B, UserId::new(300)] {
        submit(&data, user, "someone", "Song");
    }
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    for song in 0..3 {
        data.gp_reveal_and_advance(G, 0, song, NOW).unwrap();
    }
    submit(&data, A, "alice", "Song");
    submit(&data, B, "bob", "Song");
    let mut closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    // Nothing to play: only what the close itself says matters here.
    closed.next = crack_gp::gp::GpNext::Finished(vec![]);
    let fake = Arc::new(FakeTransport::default());
    gp_after_close(playback(&data, &fake), closed)
        .await
        .unwrap();
    assert!(fake.texts().last().unwrap().contains("<@300>"));
}

#[tokio::test]
async fn a_close_whose_edit_fails_is_posted_instead() {
    let data = data();
    let opened = game_with(&data, &["first", "second"]);
    data.gp_set_prompt_message(G, 0, TC, MessageId::new(77))
        .unwrap();
    let closed = data
        .gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .unwrap();
    let fake = Arc::new(FakeTransport::default());
    *fake.edit_error.lock().unwrap() = Some(TransportError::UnknownMessage);
    gp_after_close(playback(&data, &fake), closed)
        .await
        .unwrap();
    assert_eq!(
        fake.ops(),
        vec![
            Op::Edit(TC.get(), 77),
            Op::Send(TC.get()),
            Op::Send(TC.get())
        ]
    );
}

/// A game of `rounds` prompts, bob's one song submitted, the window closed,
/// and the song message recorded as message 88.
fn one_song_playing(data: &Data, rounds: &[&str]) {
    let opened = game_with_reveal(data, rounds, None, GpReveal::Round);
    submit(data, B, "bob", "Song");
    data.gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .unwrap();
    data.gp_set_track_message(G, 0, 0, TC, MessageId::new(88))
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_reveal_replaces_the_song_message_and_its_controls() {
    let data = data();
    one_song_playing(&data, &["only"]);
    let fake = Arc::new(FakeTransport::default());
    gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard)
        .await
        .unwrap();
    assert_eq!(fake.ops()[0], Op::Edit(TC.get(), 88));
    let reveal = fake.sent.lock().unwrap()[0].clone();
    assert!(!reveal.cards.is_empty() && reveal.rows.is_empty());
}

/// However the song ended, the advance takes that path and the song keeps it:
/// the round's results derive the payout from it again (#423).
#[tokio::test(start_paused = true)]
async fn the_advance_keeps_how_much_of_the_song_was_heard() {
    for played in [GpPlayed::Heard, GpPlayed::CutShort, GpPlayed::Never] {
        let data = data();
        one_song_playing(&data, &["first", "second"]);
        let fake = Arc::new(FakeTransport::default());
        gp_advance_track(playback(&data, &fake), 0, 0, played)
            .await
            .unwrap();
        assert_eq!(game(&data).rounds[0].tracks[0].played, played);
    }
}

#[tokio::test(start_paused = true)]
async fn a_reveal_whose_edit_fails_is_posted_instead() {
    let data = data();
    one_song_playing(&data, &["only"]);
    let fake = Arc::new(FakeTransport::default());
    *fake.edit_error.lock().unwrap() = Some(TransportError::UnknownMessage);
    gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard)
        .await
        .unwrap();
    assert_eq!(
        fake.ops()[..2],
        [Op::Edit(TC.get(), 88), Op::Send(TC.get())]
    );
}

#[tokio::test(start_paused = true)]
async fn the_rounds_last_reveal_posts_its_results_and_marks_them() {
    let data = data();
    one_song_playing(&data, &["first", "second"]);
    let fake = Arc::new(FakeTransport::default());
    gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard)
        .await
        .unwrap();
    // The reveal edit, the results, then round two's prompt.
    assert_eq!(
        fake.ops(),
        vec![
            Op::Edit(TC.get(), 88),
            Op::Send(TC.get()),
            Op::Send(TC.get())
        ]
    );
    assert!(game(&data).rounds[0].results_posted);
}

#[tokio::test(start_paused = true)]
async fn a_failed_results_post_leaves_the_round_owed_and_the_game_moves_on() {
    let data = data();
    one_song_playing(&data, &["first", "second"]);
    let fake = Arc::new(FakeTransport::default());
    fail_sends(&fake, 1);
    gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard)
        .await
        .unwrap();
    assert!(
        !game(&data).rounds[0].results_posted,
        "the next resume posts it"
    );
    assert_eq!(fake.ops().len(), 3, "round two still opens");
    assert_eq!(game(&data).current_round, 1);
}

#[tokio::test(start_paused = true)]
async fn the_games_last_reveal_posts_the_final_scoreboard() {
    let data = data();
    one_song_playing(&data, &["only"]);
    let fake = Arc::new(FakeTransport::default());
    gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard)
        .await
        .unwrap();
    let last = fake.ops().len() - 1;
    assert_eq!(embed_title(&fake, last), GP_GAME_OVER);
    assert!(!data.gp_is_active(G), "a finished game is removed");
}

#[tokio::test(start_paused = true)]
async fn a_final_scoreboard_that_cannot_be_posted_is_an_error_and_the_game_is_gone() {
    let data = data();
    let opened = game_with_settings(&data, &["only"], None, GpReveal::Song, false);
    submit(&data, B, "bob", "Song");
    data.gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .unwrap();
    data.gp_set_track_message(G, 0, 0, TC, MessageId::new(88))
        .unwrap();
    let fake = Arc::new(FakeTransport::default());
    // The reveal is an edit, so the first send is the scoreboard.
    fail_sends(&fake, 1);
    let out = gp_advance_track(playback(&data, &fake), 0, 0, GpPlayed::Heard).await;
    assert!(out.is_err(), "the scoreboard's `?` propagates");
    assert!(!data.gp_is_active(G), "the game is removed before the post");
}

#[tokio::test]
async fn a_song_that_fails_to_post_twice_aborts_the_game() {
    let data = data();
    let start = playing_with_title(&data, "Song", GpReveal::Song);
    let fake = Arc::new(FakeTransport::default());
    fail_sends(&fake, 2);
    gp_play_track(&playback(&data, &fake), start).await.unwrap();
    assert_eq!(
        fake.ops(),
        vec![Op::Send(TC.get()), Op::Send(TC.get()), Op::Send(TC.get())]
    );
    assert_eq!(fake.texts().last().unwrap(), GP_ABORTED);
    assert!(!data.gp_is_active(G));
}

/// A game's song is nobody's: it goes in on the house's turn.
#[tokio::test(start_paused = true)]
async fn a_games_clip_is_queued_as_the_houses() {
    let data = data();
    let start = playing_with_title(&data, "Song", GpReveal::Song);
    data.claim_playback(G, PlaybackOwner::Game).unwrap();
    let fake = Arc::new(FakeTransport::default());
    gp_play_track(&playback(&data, &fake), start).await.unwrap();
    let queued: Vec<_> = data
        .queue(G)
        .entries()
        .iter()
        .map(|e| (e.standing, e.requester))
        .collect();
    assert_eq!(queued, [(Standing::House, Some(Requester::Auto))]);
}

#[tokio::test(start_paused = true)]
async fn the_window_warning_is_a_line() {
    let data = data();
    let opened = game_with(&data, &["first"]);
    submit(&data, B, "bob", "Song");
    let fake = Arc::new(FakeTransport::default());
    gp_spawn_window_timer_secs(playback(&data, &fake), opened.generation, TC, 40);
    tokio::time::sleep(Duration::from_secs(11)).await;
    let sent = fake.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "the warning, and the close not yet");
    assert!(sent[0].cards.is_empty());
    assert!(sent[0]
        .content
        .as_deref()
        .unwrap()
        .starts_with(GP_WINDOW_WARNING));
}

#[tokio::test]
async fn a_click_is_answered_once_privately_and_never_acknowledged() {
    let press = FakePress::default();
    gp_answer_component(&press, "noted".into()).await.unwrap();
    assert_eq!(
        press.ops(),
        vec![PressOp::Respond {
            ephemeral: true,
            text: "noted".into()
        }]
    );
}

/// The backstop `/gp end` leaves behind collects the game it was spawned for
/// if that game's `End` never came, and nothing else (#423).
#[tokio::test(start_paused = true)]
async fn the_end_backstop_collects_its_own_game_and_only_that() {
    let data = data();
    game_with(&data, &["first"]);
    let first = data.gp_park_for_end(G, A, false).unwrap();
    gp_spawn_park_backstop(data.clone(), G, first.started_at);
    tokio::time::sleep(Duration::from_secs(GP_PARK_GRACE_SECS + 1)).await;
    assert!(
        !data.gp_is_active(G),
        "its End never came, so it is collected"
    );

    // A game parked after another `/gp end`'s backstop was spawned.
    let data = super::test_glue::data();
    game_with(&data, &["first"]);
    let first = data.gp_park_for_end(G, A, false).unwrap();
    gp_spawn_park_backstop(data.clone(), G, first.started_at);
    assert!(data.gp_remove_if_parked(G), "its End collects it");
    game_started_at(&data, NOW + 5);
    data.gp_park_for_end(G, A, false).unwrap();
    tokio::time::sleep(Duration::from_secs(GP_PARK_GRACE_SECS + 1)).await;
    assert!(data.gp_is_active(G), "not the game it was spawned for");
}

#[tokio::test]
async fn saves_acknowledge_before_storage_and_answer_privately() {
    use super::playback::gp_save_component;
    use crate::messaging::messages::{GP_ALREADY_SAVED, GP_SAVED};
    for (result, text) in [
        (Ok(true), GP_SAVED.to_string()),
        (Ok(false), GP_ALREADY_SAVED.to_string()),
        (
            Err(crate::CrackedError::NoDatabasePool),
            crate::CrackedError::NoDatabasePool.to_string(),
        ),
    ] {
        let press = FakePress::default();
        gp_save_component(&press, async {
            assert_eq!(
                press.ops(),
                vec![PressOp::Acknowledge],
                "acknowledge before database work"
            );
            result
        })
        .await
        .unwrap();
        assert_eq!(
            press.ops(),
            vec![
                PressOp::Acknowledge,
                PressOp::Followup {
                    ephemeral: true,
                    text
                }
            ]
        );
    }
}

#[tokio::test]
async fn a_save_does_not_write_if_acknowledgement_fails() {
    let press = FakePress::default();
    *press.ack_error.lock().unwrap() = Some(TransportError::Other("offline".into()));
    super::playback::gp_save_component(&press, async {
        panic!("no storage write after a failed acknowledgement");
        #[allow(unreachable_code)]
        Ok(true)
    })
    .await
    .unwrap();
    assert_eq!(press.ops(), vec![PressOp::Acknowledge]);
}
