use crate::gp_prompts::{GpCategories, GpCategory, GpPrompt};
use ::serenity::all::{GuildId, MessageId, UserId};
use crack_common::errors::CrackedError;
use crack_common::format::DESCRIPTION_MAX;
use crack_common::message::CrackedMessage;
use crack_common::messages::{
    GP_FOOLED_EVERYONE, GP_FULL_SONG, GP_GAME_OVER, GP_GUESSED_RIGHT, GP_LIKES, GP_LIKE_HINT,
    GP_LIKE_LABEL, GP_LOST, GP_NOBODY_GUESSED, GP_NOBODY_YET, GP_PROMPT_CLOSES_TITLE,
    GP_PROMPT_HOW_TO_TITLE, GP_RESULTS_GUESSED_BY, GP_RESULTS_GUESSED_COUNT,
    GP_RESULTS_NOBODY_SCORED, GP_RESULTS_THIS_ROUND, GP_RESULTS_TITLE, GP_REVEAL, GP_REVEAL_HELD,
    GP_ROUND_HINT, GP_ROUND_TITLE, GP_SCOREBOARD, GP_SELECT_PLACEHOLDER, GP_SONG_TITLE,
    GP_STATUS_GUESSED, GP_STATUS_PLAYING, GP_STATUS_PROMPT, GP_STATUS_SUBMITTED,
    GP_STATUS_SUBMITTING, GP_TITLE, GP_TRACK_FAILED, GP_TRACK_FAILED_NOTE, GP_WINDOW_CLOSED,
    GP_WINDOW_CLOSED_SONGS, GP_WINDOW_EMPTY, GP_WINDOW_WARNING,
};
use crack_common::render::{render, RenderCx, Rendered};
use crack_music::music::PlaybackOwner;
use std::{collections::HashMap, sync::Arc, time::Duration};

use super::test_support::*;
use super::*;
use crack_music::music::ops::test_support::test_music_data;
use crack_types::discord::ToRef;
use rand::{rngs::StdRng, SeedableRng};

/// A clip that never fires in the pure-state tests, but proves the setting is
/// carried from `/gp start` all the way to `GpTrackStart`.
fn clip() -> GpClip {
    GpClip {
        start: Duration::from_secs(GP_DEFAULT_CLIP_START_SECS),
        length: Duration::from_secs(GP_DEFAULT_CLIP_LENGTH_SECS),
    }
}

#[test]
fn start_opens_round_one() {
    let data = data();
    assert_eq!(
        data.gp_submit(G, A, "a".into(), track("x"), &[])
            .unwrap_err(),
        CrackedError::NoGameInProgress
    );
    let opened = game_with(&data, &["p1", "p2"]);
    assert_eq!((opened.round_idx, opened.total_rounds), (0, 2));
    assert_eq!(opened.prompt, "p1");
    assert_eq!(opened.closes_at, NOW + TIMER as i64);
    assert_eq!(opened.generation, 1);
    assert_eq!(opened.text_channel, TC);
    let g = game(&data);
    assert_eq!(g.phase, GpPhase::Submitting);
    assert_eq!(g.rounds[0].closes_at, Some(NOW + TIMER as i64));
    // The game owns playback from the start; there is no lobby.
    assert!(data.gp_is_active(G));
    assert_eq!(data.gp_voice_channel(G), Some(VC));
    assert!(data.gp_window_open(G).is_ok());
    assert_eq!(
        data.gp_start(
            G,
            B,
            "bob".into(),
            VC,
            TC,
            GpCategories::all(),
            prompts(&["x"]),
            TIMER,
            None,
            GpReveal::Song,
            true,
            NOW
        )
        .unwrap_err(),
        CrackedError::GameAlreadyRunning
    );
    assert_eq!(
        data.gp_start(
            GuildId::new(2),
            B,
            "bob".into(),
            VC,
            TC,
            GpCategories::all(),
            vec![],
            TIMER,
            None,
            GpReveal::Song,
            true,
            NOW
        )
        .unwrap_err(),
        CrackedError::Other("That category has no prompts.")
    );
}

#[test]
fn a_game_of_several_categories_shows_each_rounds() {
    let several = data();
    let opened = several
        .gp_start(
            G,
            A,
            "alice".into(),
            VC,
            TC,
            GpCategories::new([GpCategory::Car, GpCategory::Chill]).unwrap(),
            vec![
                GpPrompt {
                    category: GpCategory::Car,
                    text: "p1".into(),
                },
                GpPrompt {
                    category: GpCategory::Chill,
                    text: "p2".into(),
                },
            ],
            TIMER,
            None,
            GpReveal::default(),
            true,
            NOW,
        )
        .unwrap();
    assert_eq!(opened.category, Some(GpCategory::Car));
    let closed = several.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert_eq!(
        closed.category,
        Some(GpCategory::Car),
        "the closed embed keeps it"
    );
    let GpNext::Window(next) = &closed.next else {
        panic!("an empty round moves straight on");
    };
    assert_eq!(next.category, Some(GpCategory::Chill));
    let v = serde_json::to_value(embed_of(gp_prompt_embed(&GpPromptView::from(next)))).unwrap();
    assert_eq!(v["description"], "🌿 Altered-State / Chill\n**p2**");

    // A game of one category said which when it started.
    let one = data();
    assert_eq!(game_with(&one, &["p1"]).category, None);
}

#[test]
fn resubmit_replaces() {
    let data = data();
    game_with(&data, &["p1"]);
    let first = submit(&data, B, "bob", "one");
    assert_eq!(
        first,
        GpSubmitOutcome {
            replaced: false,
            submitted: 1,
            everyone_in: false,
            of: 0,
            generation: 1
        }
    );
    let second = submit(&data, B, "bob", "two");
    assert!(second.replaced);
    assert_eq!(second.submitted, 1);
    let g = game(&data);
    assert_eq!(g.rounds[0].submissions.len(), 1);
    assert_eq!(g.rounds[0].submissions[&B].get_title(), "two");
    assert_eq!(g.players.get(&B).map(String::as_str), Some("bob"));
}

#[test]
fn everyone_in_is_set_based() {
    let data = data();
    game_with(&data, &["p1"]);
    // Nobody known in the VC (cache miss): never closes early.
    assert!(!submit(&data, A, "alice", "a").everyone_in);
    // Bob is in the VC and hasn't submitted.
    let out = data
        .gp_submit(G, A, "alice".into(), track("a2"), &[A, B])
        .unwrap();
    assert!(!out.everyone_in);
    // Bob submits; carol (a leaver) isn't in the VC list, so she doesn't block.
    let out = data
        .gp_submit(G, B, "bob".into(), track("b"), &[A, B])
        .unwrap();
    assert!(out.everyone_in);
    // A newcomer who hasn't submitted blocks again.
    let out = data
        .gp_submit(G, B, "bob".into(), track("b2"), &[A, B, C])
        .unwrap();
    assert!(!out.everyone_in);
}

#[test]
fn too_many_players_per_round() {
    let data = data();
    game_with(&data, &["p1"]);
    for i in 0..GP_MAX_PLAYERS as u64 {
        submit(&data, UserId::new(1000 + i), &format!("u{i}"), "t");
    }
    // An existing submitter may still swap their song...
    assert!(submit(&data, UserId::new(1000), "u0", "t2").replaced);
    // ...but a 26th distinct submitter may not.
    assert_eq!(
        data.gp_submit(G, UserId::new(5000), "new".into(), track("t"), &[])
            .unwrap_err(),
        CrackedError::TooManyPlayers(GP_MAX_PLAYERS)
    );
}

#[test]
fn close_shuffles_and_plays() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert_eq!((closed.round_idx, closed.total_rounds), (0, 2));
    assert_eq!(closed.prompt, "p1");
    assert_eq!(closed.count, 3);
    let GpNext::Track(start) = &closed.next else {
        panic!("expected a track, got {:?}", closed.next);
    };
    assert_eq!(
        (start.round_idx, start.track_idx, start.total_tracks),
        (0, 0, 3)
    );
    assert!(start.guessable);
    assert_eq!(start.prompt, "p1");
    assert_eq!(
        start.players,
        vec![
            (A, "alice".to_string()),
            (B, "bob".to_string()),
            (C, "carol".to_string())
        ]
    );
    let g = game(&data);
    assert_eq!(g.phase, GpPhase::Playing);
    assert_eq!(g.generation, 2);
    assert!(g.rounds[0].submissions.is_empty());
    assert_eq!(g.rounds[0].closes_at, None);
    let mut submitters: Vec<UserId> = g.rounds[0].tracks.iter().map(|t| t.submitter).collect();
    submitters.sort_unstable();
    assert_eq!(submitters, vec![A, B, C]);
    // Seeded shuffles are reproducible.
    let data2 = data_with_same_round();
    let closed2 = data2.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let GpNext::Track(start2) = closed2.next else {
        unreachable!()
    };
    assert_eq!(start2.track.get_title(), start.track.get_title());
    // Submissions are closed now.
    assert_eq!(
        data.gp_submit(G, A, "alice".into(), track("late"), &[])
            .unwrap_err(),
        CrackedError::WindowClosed
    );
    assert_eq!(
        data.gp_window_open(G).unwrap_err(),
        CrackedError::WindowClosed
    );
}

fn data_with_same_round() -> GpData {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data
}

#[test]
fn close_zero_submissions_skips_to_next_window() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    let closed = data.gp_close_window(G, A, &mut rng(), NOW + 5).unwrap();
    assert_eq!(closed.count, 0);
    let GpNext::Window(opened) = &closed.next else {
        panic!("expected next window, got {:?}", closed.next);
    };
    assert_eq!(opened.round_idx, 1);
    assert_eq!(opened.prompt, "p2");
    assert_eq!(opened.closes_at, NOW + 5 + TIMER as i64);
    let g = game(&data);
    assert_eq!(g.phase, GpPhase::Submitting);
    assert_eq!(g.current_round, 1);
}

#[test]
fn close_zero_submissions_finishes_on_last_round() {
    let data = data();
    game_with(&data, &["only"]);
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert!(matches!(closed.next, GpNext::Finished(_)));
    let g = game(&data);
    assert_eq!(g.phase, GpPhase::Finished);
    assert!(data.gp_is_active(G));
    // No window to close any more.
    assert_eq!(
        data.gp_close_window(G, A, &mut rng(), NOW).unwrap_err(),
        CrackedError::WindowClosed
    );
    data.gp_remove(G);
    assert!(!data.gp_is_active(G));
}

#[test]
fn close_if_generation_guard() {
    let data = data();
    let opened = game_with(&data, &["p1", "p2"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    // A timer from a generation that never existed does nothing.
    assert!(data.gp_close_window_if(G, 99, &mut rng(), NOW).is_none());
    assert!(data.gp_warning_if(G, 99).is_none());
    // The right generation warns and closes.
    let w = data.gp_warning_if(G, opened.generation).unwrap();
    assert_eq!(
        (w.round_idx, w.count, w.closes_at),
        (0, 2, opened.closes_at)
    );
    assert_eq!(w.prompt, "p1");
    let closed = data
        .gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .unwrap();
    assert_eq!(closed.count, 2);
    // The same timer firing again (or the host) is a no-op / error now.
    assert!(data
        .gp_close_window_if(G, opened.generation, &mut rng(), NOW)
        .is_none());
    assert!(data.gp_warning_if(G, opened.generation).is_none());
    assert_eq!(
        data.gp_close_window(G, A, &mut rng(), NOW).unwrap_err(),
        CrackedError::WindowClosed
    );
    // No game at all.
    assert!(data
        .gp_close_window_if(GuildId::new(9), 1, &mut rng(), NOW)
        .is_none());
}

#[test]
fn host_close_permissions() {
    let data = data();
    game_with(&data, &["p1"]);
    assert_eq!(
        data.gp_close_window(G, B, &mut rng(), NOW).unwrap_err(),
        CrackedError::NotGameHost
    );
    assert_eq!(
        data.gp_close_window(GuildId::new(9), A, &mut rng(), NOW)
            .unwrap_err(),
        CrackedError::NoGameInProgress
    );
}

#[test]
fn single_submission_is_likes_only() {
    let data = data();
    // Round 0 gets both of them in, so bob is a player for round 1 even
    // though he sits that one out.
    game_with(&data, &["p1", "p2"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();

    submit(&data, A, "alice", "a2");
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let GpNext::Track(start) = &closed.next else {
        unreachable!()
    };
    assert!(!start.guessable);
    assert_eq!(start.total_tracks, 1);
    // No dropdown, so no guessing -- even for a player.
    assert_eq!(
        data.gp_record_guess(G, 1, 0, B, "bob".into(), A)
            .unwrap_err(),
        CrackedError::NotGuessable
    );
    // Watching is still not playing.
    assert_eq!(
        data.gp_toggle_like(G, 1, 0, D, "dave".into()).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    // ...but a player's likes still count.
    assert_eq!(
        data.gp_toggle_like(G, 1, 0, B, "bob".into()).unwrap(),
        GpLikeOutcome::Liked(1)
    );
    let before = game(&data).scores.get(&A).copied().unwrap_or(0);
    let res = data.gp_reveal_and_advance(G, 1, 0, NOW).unwrap();
    assert!(!res.guessable);
    assert!(!res.fooled_everyone);
    assert!(res.correct.is_empty());
    assert_eq!(res.likes, 1);
    assert_eq!(
        game(&data).scores.get(&A),
        Some(&(before + GP_POINTS_PER_LIKE))
    );
    assert!(matches!(res.next, GpNext::Finished(_)));
}

/// Submitting is what makes someone a player, and it sticks for the rest of
/// the game: sitting a round out does not put them back outside it.
#[test]
fn membership_is_earned_by_submitting_and_sticks() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    // The host counts before submitting so they can watch their own game...
    assert!(data.gp_require_player(G, A).is_ok());
    // ...but nobody else does.
    assert_eq!(
        data.gp_require_player(G, B).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    submit(&data, B, "bob", "b");
    assert!(data.gp_require_player(G, B).is_ok());
    assert_eq!(
        data.gp_require_player(G, D).unwrap_err(),
        CrackedError::NotAGamePlayer
    );

    // Play round 0 out; bob submits nothing in round 1 but stays a player.
    submit(&data, A, "alice", "a");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert_eq!(game(&data).current_round, 1);
    assert!(data.gp_require_player(G, B).is_ok());
    assert_eq!(
        data.gp_require_player(G, D).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
}

#[test]
fn votes_required_is_a_majority() {
    // Strict majority of the eligible voters (everyone in the channel bar the
    // song's submitter), so one player can never skip for the whole room.
    assert_eq!(gp_votes_required(4), 3);
    assert_eq!(gp_votes_required(3), 2);
    assert_eq!(gp_votes_required(2), 2);
    assert_eq!(gp_votes_required(1), 1);
    // An empty or uncached voice channel must not make zero votes enough.
    assert_eq!(gp_votes_required(0), 1);
}

#[test]
fn vote_skip_needs_a_majority() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");

    // Nothing is playing yet.
    assert_eq!(
        data.gp_vote_skip(G, A, "alice".into(), &[A, B, C])
            .unwrap_err(),
        CrackedError::GameNotPlaying
    );

    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let vc = [A, B, C];
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let voters: Vec<UserId> = vc.iter().copied().filter(|u| *u != s0).collect();

    // Watching is not playing.
    assert_eq!(
        data.gp_vote_skip(G, D, "dave".into(), &vc).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    // The submitter does not vote on their own song -- they pull it, and the
    // pull is not recorded as a vote.
    assert_eq!(
        data.gp_vote_skip(G, s0, "self".into(), &vc).unwrap(),
        GpVoteSkipOutcome::OwnSong
    );
    assert!(game(&data).rounds[0].tracks[0].skip_votes.is_empty());
    // Pulling is idempotent: it never trips the already-voted guard.
    assert_eq!(
        data.gp_vote_skip(G, s0, "self".into(), &vc).unwrap(),
        GpVoteSkipOutcome::OwnSong
    );

    // The submitter is out of the pool, so the other two carry the vote.
    assert_eq!(
        data.gp_vote_skip(G, voters[0], "v0".into(), &vc).unwrap(),
        GpVoteSkipOutcome::Counted {
            votes: 1,
            needed: 1
        }
    );
    // Voting twice does not carry the vote.
    assert_eq!(
        data.gp_vote_skip(G, voters[0], "v0".into(), &vc)
            .unwrap_err(),
        CrackedError::AlreadyVotedSkip
    );
    assert_eq!(
        data.gp_vote_skip(G, voters[1], "v1".into(), &vc).unwrap(),
        GpVoteSkipOutcome::Passed
    );

    // Votes belong to the song, so the next one starts clean.
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert!(matches!(res.next, GpNext::Track(_)));
    assert!(game(&data).rounds[0].tracks[1].skip_votes.is_empty());
    let s1 = game(&data).rounds[0].tracks[1].submitter;
    let next_voter = vc.iter().copied().find(|u| *u != s1).unwrap();
    assert_eq!(
        data.gp_vote_skip(G, next_voter, "v".into(), &vc).unwrap(),
        GpVoteSkipOutcome::Counted {
            votes: 1,
            needed: 1
        }
    );
}

/// `/gp end` leaves the game in the map on purpose: `stop()` only queues the
/// `End`, so removing it there would beat the event and hand it to autoplay.
/// Collection is the track-end handler's job, and only a *parked* game is its
/// to collect.
#[test]
fn parked_game_is_collected_by_the_track_end_and_not_before() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();

    // A game that is merely running is not anyone's to collect.
    assert!(!data.gp_remove_if_parked(G));
    assert!(data.gp_is_active(G));

    data.gp_park_for_end(G, A, false).unwrap();
    // Still present, which is the whole point -- the global handler has to see
    // a game when the End that stop() queued finally lands.
    assert!(data.gp_is_active(G));
    // ...and inert, so the game's own handlers do not reveal or advance on it.
    assert!(data.gp_reveal_and_advance(G, 0, 0, NOW).is_none());

    assert!(data.gp_remove_if_parked(G));
    assert!(!data.gp_is_active(G));
    // Idempotent: a second End, or the command's backstop, finds nothing.
    assert!(!data.gp_remove_if_parked(G));
}

/// Two `/gp end`s about ten seconds apart put the first one's backstop inside
/// the second game's parked window. It must collect only the game it was
/// spawned for (#423).
#[test]
fn a_stale_end_backstop_leaves_the_next_parked_game_alone() {
    let data = data();
    game_with(&data, &["first"]);
    let first = data.gp_park_for_end(G, A, false).unwrap();
    // Its `End` collected it, as it almost always does.
    assert!(data.gp_remove_if_parked(G));
    // A second game, started five seconds later, is ended too.
    game_started_at(&data, NOW + 5);
    data.gp_park_for_end(G, A, false).unwrap();
    // The first `/gp end`'s backstop wakes now.
    assert!(!data.gp_collect_parked(G, first.started_at));
    assert!(
        data.gp_is_active(G),
        "the second game waits for its own End"
    );
    // Its own backstop may collect it.
    assert!(data.gp_collect_parked(G, NOW + 5));
    assert!(!data.gp_is_active(G));
}

/// The backstop never collects a game that is not parked, even its own.
#[test]
fn the_end_backstop_leaves_a_running_game_alone() {
    let data = data();
    game_with(&data, &["first"]);
    assert!(!data.gp_collect_parked(G, NOW));
    assert!(data.gp_is_active(G));
}

/// A vote to hear more of a song is first-hand evidence it was playing, and
/// outranks whatever the play time says afterwards. A skip vote is not: a dead
/// link is silent, and silence is what makes people reach for `/gp voteskip`.
#[test]
fn a_full_song_vote_beats_the_played_threshold() {
    let data = data();
    game_with_clip(&data, &["p1"], Some(clip()));
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let vc = [A, B, C];
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let voter = vc.iter().copied().find(|u| *u != s0).unwrap();

    assert!(!data.gp_heard_by_vote(G, 0, 0));

    // A skip vote is not evidence of anything being audible.
    let skipper = vc
        .iter()
        .copied()
        .find(|u| *u != s0 && *u != voter)
        .unwrap();
    data.gp_vote_skip(G, skipper, "s".into(), &vc).unwrap();
    assert!(!data.gp_heard_by_vote(G, 0, 0));

    // One vote for more of it is, even before the vote carries.
    assert_eq!(
        data.gp_vote_full(G, voter, "v".into(), &vc).unwrap(),
        GpVoteFullOutcome::Counted {
            votes: 1,
            needed: 1
        }
    );
    assert!(data.gp_heard_by_vote(G, 0, 0));
    assert!(!data.gp_plays_full(G, 0, 0), "not carried yet");

    // Out of range, and an absent game, are not evidence either.
    assert!(!data.gp_heard_by_vote(G, 0, 99));
    assert!(!data.gp_heard_by_vote(GuildId::new(9), 0, 0));
}

/// A submitter gets the same answer whether or not the song has already been
/// voted up: it is never theirs to vote on.
#[test]
fn vote_full_tells_the_submitter_the_same_thing_either_way() {
    let data = data();
    game_with_clip(&data, &["p1"], Some(clip()));
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let vc = [A, B, C];
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let voters: Vec<UserId> = vc.iter().copied().filter(|u| *u != s0).collect();

    assert_eq!(
        data.gp_vote_full(G, s0, "self".into(), &vc).unwrap_err(),
        CrackedError::CannotVoteOwnSongFull
    );
    // Carry it, then ask again: still their own song, still the same answer.
    data.gp_vote_full(G, voters[0], "v0".into(), &vc).unwrap();
    data.gp_vote_full(G, voters[1], "v1".into(), &vc).unwrap();
    assert!(data.gp_plays_full(G, 0, 0));
    assert_eq!(
        data.gp_vote_full(G, s0, "self".into(), &vc).unwrap_err(),
        CrackedError::CannotVoteOwnSongFull
    );
}

/// A clip has to fit the song. Seeking past the end comes back as an immediate
/// `End`, which the game would read as a dead link and score nobody for.
#[test]
fn clip_fits_itself_to_the_song() {
    let c = GpClip {
        start: Duration::from_secs(30),
        length: Duration::from_secs(45),
    };
    let secs = |s| Some(Duration::from_secs(s));

    // Comfortably long enough: untouched.
    assert_eq!(c.for_duration(secs(240)), c);
    // Exactly long enough: still untouched.
    assert_eq!(c.for_duration(secs(75)), c);
    // Unknown duration: trust the offset, nothing better to go on.
    assert_eq!(c.for_duration(None), c);

    // Too short for start+length: take the last `length` instead of seeking
    // past the end.
    assert_eq!(
        c.for_duration(secs(60)),
        GpClip {
            start: Duration::from_secs(15),
            length: Duration::from_secs(45)
        }
    );
    // Shorter than the clip itself: play all of it, from the top.
    assert_eq!(
        c.for_duration(secs(20)),
        GpClip {
            start: Duration::ZERO,
            length: Duration::from_secs(20)
        }
    );
}

/// The "did the room hear it" bar has to scale with what was meant to play, or
/// a clip that ran to its end is scored as a dead link.
#[test]
fn min_played_scales_with_the_intended_length() {
    // A whole song keeps the flat thirty seconds.
    assert_eq!(gp_min_played(Some(Duration::from_secs(240))), GP_MIN_PLAYED);
    assert_eq!(gp_min_played(None), GP_MIN_PLAYED);
    // A 45s clip needs 22.5s, not 30 -- which would be most of the clip.
    assert_eq!(
        gp_min_played(Some(Duration::from_secs(45))),
        Duration::from_millis(22_500)
    );
    // A 20s clip needs 10s. Under the old absolute rule it could never clear
    // the bar at all, so every short clip scored nobody.
    assert_eq!(
        gp_min_played(Some(Duration::from_secs(20))),
        Duration::from_secs(10)
    );
}

/// Voting a song up to full length: same pool as voteskip, but the submitter
/// is barred outright rather than given a pull -- it is their own bonus.
#[test]
fn vote_full_carries_on_a_majority() {
    let data = data();
    game_with_clip(&data, &["p1"], Some(clip()));
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let vc = [A, B, C];
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let voters: Vec<UserId> = vc.iter().copied().filter(|u| *u != s0).collect();

    assert!(!data.gp_plays_full(G, 0, 0));
    // Not a player, and not the submitter's to vote for.
    assert_eq!(
        data.gp_vote_full(G, D, "dave".into(), &vc).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    assert_eq!(
        data.gp_vote_full(G, s0, "self".into(), &vc).unwrap_err(),
        CrackedError::CannotVoteOwnSongFull
    );

    assert_eq!(
        data.gp_vote_full(G, voters[0], "v0".into(), &vc).unwrap(),
        GpVoteFullOutcome::Counted {
            votes: 1,
            needed: 1
        }
    );
    assert_eq!(
        data.gp_vote_full(G, voters[0], "v0".into(), &vc)
            .unwrap_err(),
        CrackedError::AlreadyVotedFull
    );
    assert!(!data.gp_plays_full(G, 0, 0));

    assert_eq!(
        data.gp_vote_full(G, voters[1], "v1".into(), &vc).unwrap(),
        GpVoteFullOutcome::Passed
    );
    // The clip timer asks this before it stops anything.
    assert!(data.gp_plays_full(G, 0, 0));
    assert_eq!(
        data.gp_vote_full(G, voters[0], "v0".into(), &vc).unwrap(),
        GpVoteFullOutcome::AlreadyFull
    );

    // The submitter is paid for it at the reveal.
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert!(res.played_full);
    let scored = game(&data).scores.get(&s0).copied().unwrap_or(0);
    assert!(
        scored >= GP_POINTS_FULL_SONG,
        "submitter should have the full-song bonus, got {scored}"
    );
}

/// A game already playing whole songs has nothing to vote up.
#[test]
fn vote_full_needs_a_game_playing_clips() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert_eq!(
        data.gp_vote_full(G, A, "alice".into(), &[A, B])
            .unwrap_err(),
        CrackedError::NotPlayingClips
    );
}

/// The clip setting has to survive from `/gp start` to the song that plays.
#[test]
fn clip_setting_reaches_the_track() {
    let data = data();
    game_with_clip(&data, &["p1"], Some(clip()));
    submit(&data, A, "alice", "a");
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let GpNext::Track(start) = &closed.next else {
        unreachable!()
    };
    assert_eq!(start.clip, Some(clip()));
    // The timer keys off this, the same way the window timer does.
    assert_eq!(start.generation, game(&data).generation);
    assert!(data.gp_clip_still_current(G, start.generation, 0, 0));
    assert!(!data.gp_clip_still_current(G, start.generation + 1, 0, 0));
    assert!(!data.gp_clip_still_current(G, start.generation, 0, 1));
}

/// The pool the majority is measured against has to be the people who may
/// actually vote. Counting a lurker sets a bar the eligible voters cannot
/// clear, and the song becomes unskippable -- in exactly the mixed channel
/// that submitters-only voting creates.
#[test]
fn vote_skip_pool_counts_players_not_bystanders() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let other = if s0 == A { B } else { A };

    // Three in the channel, two of them players, the song belongs to one of
    // those two: D cannot vote, so the one eligible voter has to be enough.
    assert_eq!(
        data.gp_vote_skip(G, D, "dave".into(), &[A, B, D])
            .unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    assert_eq!(
        data.gp_vote_skip(G, other, "other".into(), &[A, B, D])
            .unwrap(),
        GpVoteSkipOutcome::Passed
    );
}

/// Excluding the submitter from the pool is what keeps a song skippable: a
/// two-person channel would otherwise need two votes with only one eligible
/// voter, and the song could never be voted off.
#[test]
fn vote_skip_excludes_the_submitter_from_the_pool() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let other = if s0 == A { B } else { A };
    // Two in the channel, one of them the submitter: the other one decides.
    assert_eq!(
        data.gp_vote_skip(G, other, "other".into(), &[A, B])
            .unwrap(),
        GpVoteSkipOutcome::Passed
    );
}

#[test]
fn guesses_likes_and_scoring() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let g = game(&data);
    let s0 = g.rounds[0].tracks[0].submitter;
    let other = if s0 == A { B } else { A };

    // Wrong round / track are stale.
    assert_eq!(
        data.gp_record_guess(G, 1, 0, other, "other".into(), A)
            .unwrap_err(),
        CrackedError::StaleRound
    );
    assert_eq!(
        data.gp_record_guess(G, 0, 1, other, "other".into(), A)
            .unwrap_err(),
        CrackedError::StaleRound
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 1, other, "other".into())
            .unwrap_err(),
        CrackedError::StaleRound
    );
    // Watching is not playing: no guessing and no 👍 without a song in.
    assert_eq!(
        data.gp_record_guess(G, 0, 0, D, "dave".into(), s0)
            .unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, D, "dave".into()).unwrap_err(),
        CrackedError::NotAGamePlayer
    );
    // Only submitters are valid answers.
    assert_eq!(
        data.gp_record_guess(G, 0, 0, other, "other".into(), D)
            .unwrap_err(),
        CrackedError::NotAPlayer
    );
    // A guess can be changed until the song ends.
    assert_eq!(
        data.gp_record_guess(G, 0, 0, other, "other".into(), other)
            .unwrap(),
        GpGuessOutcome::Recorded
    );
    assert_eq!(
        data.gp_record_guess(G, 0, 0, other, "other".into(), s0)
            .unwrap(),
        GpGuessOutcome::Changed
    );
    assert_eq!(
        data.gp_record_guess(G, 0, 0, other, "other".into(), s0)
            .unwrap(),
        GpGuessOutcome::Recorded
    );
    // The submitter may pick on their own song; it never scores.
    data.gp_record_guess(G, 0, 0, s0, "self".into(), s0)
        .unwrap();
    // Likes: own song rejected, everyone else toggles.
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, s0, "self".into()).unwrap_err(),
        CrackedError::CannotLikeOwnSong
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, other, "other".into()).unwrap(),
        GpLikeOutcome::Liked(1)
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, other, "other".into()).unwrap(),
        GpLikeOutcome::Unliked(0)
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, other, "other".into()).unwrap(),
        GpLikeOutcome::Liked(1)
    );

    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert_eq!(res.submitter, s0);
    assert_eq!(res.correct, vec![other]);
    assert!(!res.fooled_everyone);
    assert_eq!(res.likes, 1);
    assert!(res.guessable);
    assert!(matches!(res.next, GpNext::Track(_)));
    let g = game(&data);
    assert_eq!(g.scores.get(&other), Some(&GP_POINTS_CORRECT));
    assert_eq!(g.scores.get(&s0), Some(&GP_POINTS_PER_LIKE));
    assert_eq!(g.current_track, 1);

    // Second call for the same song is a no-op.
    assert!(data.gp_reveal_and_advance(G, 0, 0, NOW).is_none());
    // Guessing on the finished song is stale now.
    assert_eq!(
        data.gp_record_guess(G, 0, 0, other, "other".into(), s0)
            .unwrap_err(),
        CrackedError::StaleRound
    );

    // Song 2: nobody guesses -> fooled everyone, game finishes.
    let s1 = g.rounds[0].tracks[1].submitter;
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert!(res.fooled_everyone);
    assert_eq!(res.likes, 0);
    assert!(matches!(res.next, GpNext::Finished(_)));
    let g = game(&data);
    assert_eq!(g.phase, GpPhase::Finished);
    assert_ne!(s1, s0);
    assert_eq!(
        g.scores.get(&s1),
        Some(&(GP_POINTS_CORRECT + GP_POINTS_FOOLED_ALL))
    );
    assert_eq!(
        data.gp_record_guess(G, 0, 1, other, "other".into(), A)
            .unwrap_err(),
        CrackedError::GameNotPlaying
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 1, other, "other".into())
            .unwrap_err(),
        CrackedError::GameNotPlaying
    );
}

/// A song that never played must not be scored. songbird reports a stream
/// it could not open as an `End` whose state is still `Errored`, and before
/// this the game happily revealed it and paid out guesses and likes for a
/// song nobody had heard.
#[test]
fn failed_track_scores_nothing_and_advances() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let submitter = game(&data).rounds[0].tracks[0].submitter;
    let guesser = if submitter == A { B } else { A };

    // A correct guess and a like, both of which would normally pay out.
    data.gp_record_guess(G, 0, 0, guesser, "guesser".into(), submitter)
        .unwrap();
    data.gp_toggle_like(G, 0, 0, guesser, "guesser".into())
        .unwrap();

    let res = data.gp_fail_and_advance(G, 0, 0, NOW).unwrap();
    assert!(res.failed);
    assert!(res.correct.is_empty(), "a correct guess must not count");
    assert!(!res.fooled_everyone, "an unheard song fools nobody");
    assert!(res.scores.iter().all(|(_, points)| *points == 0));
    // The game still moves on to the next song.
    assert!(matches!(res.next, GpNext::Track(ref s) if s.track_idx == 1));

    // The surviving song scores normally, so only the failure is skipped.
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert!(!res.failed);
    assert!(res.scores.iter().any(|(_, points)| *points > 0));
}

/// The reveal for a failed song says so, and drops the guess/like fields
/// rather than reporting zeroes for a song that never played.
#[test]
fn failed_reveal_embed_json() {
    let data = data();
    game_with_reveal(&data, &["p1"], None, GpReveal::Song);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let res = data.gp_fail_and_advance(G, 0, 0, NOW).unwrap();

    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&res)))).unwrap();
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2, "failure note and scoreboard only");
    assert_eq!(fields[0]["name"], GP_TRACK_FAILED);
    assert_eq!(fields[0]["value"], GP_TRACK_FAILED_NOTE);
    assert_eq!(fields[1]["name"], GP_SCOREBOARD);
    let names: Vec<&str> = fields.iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&GP_GUESSED_RIGHT), "{names:?}");
    assert!(!names.contains(&GP_LIKES), "{names:?}");
}

#[test]
fn tracks_then_next_prompt() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    for round in 0..2 {
        submit(&data, A, "alice", &format!("a{round}"));
        submit(&data, B, "bob", &format!("b{round}"));
        let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
        assert!(matches!(closed.next, GpNext::Track(_)));
        let first = data.gp_reveal_and_advance(G, round, 0, NOW).unwrap();
        assert!(matches!(first.next, GpNext::Track(ref s) if s.track_idx == 1));
        let second = data.gp_reveal_and_advance(G, round, 1, NOW).unwrap();
        if round == 0 {
            assert!(
                matches!(second.next, GpNext::Window(ref w) if w.round_idx == 1 && w.prompt == "p2")
            );
            assert_eq!(game(&data).phase, GpPhase::Submitting);
        } else {
            let GpNext::Finished(scores) = second.next else {
                panic!("expected finished");
            };
            assert_eq!(scores.len(), 2);
        }
    }
    assert_eq!(game(&data).phase, GpPhase::Finished);
}

#[test]
fn end_permissions_and_missing_game() {
    let data = data();
    game_with(&data, &["p1"]);
    assert_eq!(
        data.gp_park_for_end(G, B, false).unwrap_err(),
        CrackedError::NotGameHost
    );
    // Parking hands back the game as it was, but leaves it in the map so the
    // caller can stop playback before the global handler stops seeing a game.
    let g = data.gp_park_for_end(G, C, true).unwrap();
    assert_eq!(g.host, A);
    assert_eq!(g.phase, GpPhase::Submitting);
    assert!(data.gp_is_active(G));
    // Parked, the game's own handlers and timers are already inert.
    assert!(data.gp_reveal_and_advance(G, 0, 0, NOW).is_none());
    assert!(data
        .gp_close_window_if(G, g.generation, &mut rng(), NOW)
        .is_none());
    assert!(data.gp_warning_if(G, g.generation).is_none());

    assert!(data.gp_remove(G).is_some());
    assert!(!data.gp_is_active(G));
    assert_eq!(
        data.gp_park_for_end(G, A, false).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert_eq!(
        data.gp_status(G).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert_eq!(
        data.gp_window_open(G).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert!(data.gp_remove(G).is_none());
    assert!(data.gp_reveal_and_advance(G, 0, 0, NOW).is_none());
    assert_eq!(data.gp_voice_channel(G), None);
    assert_eq!(
        data.gp_record_guess(G, 0, 0, A, "a".into(), B).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert_eq!(
        data.gp_toggle_like(G, 0, 0, A, "a".into()).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert_eq!(
        data.gp_set_prompt_message(G, 0, TC, MessageId::new(1))
            .unwrap_err(),
        CrackedError::NoGameInProgress
    );
    assert!(!data.gp_is_active(G));
}

#[test]
fn message_bookkeeping() {
    let data = data();
    game_with(&data, &["p1"]);
    assert_eq!(
        data.gp_set_prompt_message(G, 3, TC, MessageId::new(1))
            .unwrap_err(),
        CrackedError::StaleRound
    );
    data.gp_set_prompt_message(G, 0, TC, MessageId::new(7))
        .unwrap();
    assert_eq!(
        data.gp_set_track_message(G, 0, 0, TC, MessageId::new(1))
            .unwrap_err(),
        CrackedError::StaleRound,
        "no tracks before the window closes"
    );
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert_eq!(closed.prompt_message, Some((TC, MessageId::new(7))));
    data.gp_set_track_message(G, 0, 0, TC, MessageId::new(42))
        .unwrap();
    assert_eq!(
        data.gp_set_track_message(G, 0, 5, TC, MessageId::new(1))
            .unwrap_err(),
        CrackedError::StaleRound
    );
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert_eq!(res.message, Some((TC, MessageId::new(42))));
    assert_eq!(res.text_channel, TC);
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert_eq!(res.message, None);
}

#[test]
fn scores_tie_break_by_name() {
    let data = data();
    game_with(&data, &["p1"]);
    submit(&data, B, "bob", "b");
    submit(&data, A, "alice", "a");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    // Carol guesses every song but her own right, so alice and bob are
    // never fooled and tie at 0; carol takes 100 a guess plus the fooled
    // bonus for the song nobody pinned on her.
    for i in 0..3 {
        let s = game(&data).rounds[0].tracks[i].submitter;
        if s != C {
            data.gp_record_guess(G, 0, i, C, "carol".into(), s).unwrap();
        }
        data.gp_reveal_and_advance(G, 0, i, NOW).unwrap();
    }
    assert_eq!(
        game(&data).sorted_scores(),
        vec![
            (C, 2 * GP_POINTS_CORRECT + GP_POINTS_FOOLED_ALL),
            (A, 0),
            (B, 0)
        ]
    );
}

#[test]
fn status_snapshots() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    submit(&data, B, "bob", "b");
    match data.gp_status(G).unwrap() {
        GpStatus::Submitting {
            host,
            round,
            total,
            prompt,
            closes_at,
            submitted,
            scores,
        } => {
            assert_eq!(host, A);
            assert_eq!((round, total), (1, 2));
            assert_eq!(prompt, "p1");
            assert_eq!(closes_at, NOW + TIMER as i64);
            assert_eq!(submitted, vec!["bob".to_string()]);
            assert_eq!(scores.len(), 2);
        },
        other => panic!("expected submitting, got {other:?}"),
    }
    submit(&data, A, "alice", "a");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    // Carol is a player, so she may guess and 👍 -- unless it is her song.
    let liker = if s0 == C { A } else { C };
    data.gp_record_guess(G, 0, 0, liker, "carol".into(), A)
        .unwrap();
    data.gp_toggle_like(G, 0, 0, liker, "carol".into()).unwrap();
    match data.gp_status(G).unwrap() {
        GpStatus::Playing {
            round,
            total,
            track,
            tracks,
            prompt,
            guessed,
            likes,
            scores,
        } => {
            assert_eq!((round, total, track, tracks), (1, 2, 1, 3));
            assert_eq!(prompt, "p1");
            assert_eq!(guessed, vec!["carol".to_string()]);
            assert_eq!(likes, 1);
            assert_eq!(scores.len(), 3);
        },
        other => panic!("expected playing, got {other:?}"),
    }
}

/// Play the current round out with no guesses, so the game moves on to the
/// next window (or finishes). Returns the play order it had.
fn play_out(data: &GpData, round_idx: usize) -> Vec<UserId> {
    let order: Vec<UserId> = game(data).rounds[round_idx]
        .tracks
        .iter()
        .map(|t| t.submitter)
        .collect();
    for i in 0..order.len() {
        data.gp_reveal_and_advance(G, round_idx, i, NOW).unwrap();
    }
    order
}

/// The order of one round must never repeat the order of the round before
/// it -- stronger, nobody may keep the slot they had -- or the position in
/// the round says whose song it is before a note has played (#450).
#[test]
fn nobody_keeps_their_slot_from_one_round_to_the_next() {
    let players = [(A, "alice"), (B, "bob"), (C, "carol")];
    for seed in 0..40u64 {
        let data = data();
        game_with(&data, &["p0", "p1", "p2", "p3"]);
        let mut rng = StdRng::seed_from_u64(seed);
        let mut previous: Option<Vec<UserId>> = None;
        for round in 0..4 {
            for (id, name) in players {
                submit(&data, id, name, &format!("{name}{round}"));
            }
            data.gp_close_window(G, A, &mut rng, NOW).unwrap();
            let order = play_out(&data, round);
            if let Some(prev) = &previous {
                for (slot, (now, then)) in order.iter().zip(prev).enumerate() {
                    assert_ne!(
                        now, then,
                        "seed {seed}, round {round}: slot {slot} kept between rounds"
                    );
                }
            }
            previous = Some(order);
        }
    }
}

/// A round nobody submitted to has no order; the constraint reaches back
/// past it to the last round that was actually played.
#[test]
fn the_previous_order_skips_an_empty_round() {
    for seed in 0..40u64 {
        let data = data();
        game_with(&data, &["p0", "p1", "p2"]);
        let mut rng = StdRng::seed_from_u64(seed);
        for (id, name) in [(A, "alice"), (B, "bob"), (C, "carol")] {
            submit(&data, id, name, name);
        }
        data.gp_close_window(G, A, &mut rng, NOW).unwrap();
        let first = play_out(&data, 0);
        // Round 1: nobody submits, straight on to round 2's window.
        let closed = data.gp_close_window(G, A, &mut rng, NOW).unwrap();
        assert!(matches!(closed.next, GpNext::Window(_)));
        for (id, name) in [(A, "alice"), (B, "bob"), (C, "carol")] {
            submit(&data, id, name, name);
        }
        data.gp_close_window(G, A, &mut rng, NOW).unwrap();
        let third: Vec<UserId> = game(&data).rounds[2]
            .tracks
            .iter()
            .map(|t| t.submitter)
            .collect();
        assert!(
            first.iter().zip(&third).all(|(a, b)| a != b),
            "seed {seed}: {first:?} then {third:?}"
        );
    }
}

/// Two songs have two orders, and forbidding the repeat would leave one:
/// the rounds would alternate, which is a tell of its own. So two-song
/// rounds are a plain shuffle, and over enough seeds one of them repeats.
#[test]
fn two_song_rounds_are_not_deranged() {
    let mut repeats = 0;
    for seed in 0..40u64 {
        let data = data();
        game_with(&data, &["p0", "p1"]);
        let mut rng = StdRng::seed_from_u64(seed);
        submit(&data, A, "alice", "a0");
        submit(&data, B, "bob", "b0");
        data.gp_close_window(G, A, &mut rng, NOW).unwrap();
        let first = play_out(&data, 0);
        submit(&data, A, "alice", "a1");
        submit(&data, B, "bob", "b1");
        data.gp_close_window(G, A, &mut rng, NOW).unwrap();
        let second: Vec<UserId> = game(&data).rounds[1]
            .tracks
            .iter()
            .map(|t| t.submitter)
            .collect();
        if first == second {
            repeats += 1;
        }
    }
    assert!(repeats > 0, "a two-song round should be free to repeat");
    assert!(repeats < 40, "and free not to");
}

/// The constraint only reaches as far as the previous order does: slots the
/// previous round did not have, and players who were not in it, are free.
#[test]
fn shuffle_against_constrains_only_the_slots_it_can() {
    let mut rng = rng();
    let ids: Vec<UserId> = (1..=5).map(UserId::new).collect();
    // A shorter previous round: only its slots are constrained.
    for _ in 0..200 {
        let mut items: Vec<(UserId, ())> = ids.iter().map(|id| (*id, ())).collect();
        shuffle_against(&mut items, &ids[..2], &mut rng);
        assert_ne!(items[0].0, ids[0]);
        assert_ne!(items[1].0, ids[1]);
    }
    // A previous round of strangers constrains nothing, and every order is
    // still reachable.
    let strangers: Vec<UserId> = (100..=104).map(UserId::new).collect();
    let mut items: Vec<(UserId, ())> = ids.iter().map(|id| (*id, ())).collect();
    shuffle_against(&mut items, &strangers, &mut rng);
    let mut seen: Vec<UserId> = items.iter().map(|(id, _)| *id).collect();
    seen.sort_unstable();
    assert_eq!(seen, ids);
    // No previous round at all: a plain shuffle.
    let mut items: Vec<(UserId, ())> = ids.iter().map(|id| (*id, ())).collect();
    shuffle_against(&mut items, &[], &mut rng);
    assert_eq!(items.len(), 5);
    // Fewer than the minimum: unconstrained even against the same players.
    let mut same = 0;
    for _ in 0..100 {
        let mut items: Vec<(UserId, ())> = ids[..2].iter().map(|id| (*id, ())).collect();
        shuffle_against(&mut items, &ids[..2], &mut rng);
        if items[0].0 == ids[0] {
            same += 1;
        }
    }
    assert!(same > 0 && same < 100);
}

/// One scoring rule, derived from the song as it stands, so the reveal, the
/// round's results and the held-back scoreboard cannot disagree.
#[test]
fn a_song_scores_from_what_the_room_did_to_it() {
    let mut t = GpTrack::new(A, track("a"));
    // Nothing happened: nobody guessed, so the submitter fooled everyone.
    assert_eq!(
        t.score(true),
        GpTrackScore {
            correct: vec![],
            fooled_everyone: true,
            points: vec![(A, GP_POINTS_FOOLED_ALL)],
        }
    );
    // Two right guesses (in a stable order), one wrong, the submitter's own
    // pick ignored; two likes; voted up to full length.
    t.guesses.insert(C, A);
    t.guesses.insert(B, A);
    t.guesses.insert(D, B);
    t.guesses.insert(A, A);
    t.likes.insert(B);
    t.likes.insert(C);
    t.play_full = true;
    assert_eq!(
        t.score(true),
        GpTrackScore {
            correct: vec![B, C],
            fooled_everyone: false,
            points: vec![
                (B, GP_POINTS_CORRECT),
                (C, GP_POINTS_CORRECT),
                (A, 2 * GP_POINTS_PER_LIKE + GP_POINTS_FULL_SONG),
            ],
        }
    );
    // A one-song round: guesses and the fooled bonus are off, the rest stands.
    assert_eq!(
        t.score(false),
        GpTrackScore {
            correct: vec![],
            fooled_everyone: false,
            points: vec![(A, 2 * GP_POINTS_PER_LIKE + GP_POINTS_FULL_SONG)],
        }
    );
    // A song cut short pays its guesses and likes, but fools nobody.
    t.play_full = false;
    t.played = GpPlayed::CutShort;
    assert_eq!(
        t.score(true),
        GpTrackScore {
            correct: vec![B, C],
            fooled_everyone: false,
            points: vec![
                (B, GP_POINTS_CORRECT),
                (C, GP_POINTS_CORRECT),
                (A, 2 * GP_POINTS_PER_LIKE),
            ],
        }
    );
    // A song that never played pays nobody, whatever was cast on it.
    t.played = GpPlayed::Never;
    assert_eq!(t.score(true), GpTrackScore::default());
}

/// Nobody guessed a song cut short, and that is not the submitter fooling the
/// room: too little of it played for anyone to place it. The bonus is the one
/// thing the played bar gates.
#[test]
fn a_song_cut_short_that_nobody_guessed_fools_nobody() {
    let mut t = GpTrack::new(A, track("a"));
    t.likes.insert(B);
    t.played = GpPlayed::CutShort;
    assert_eq!(
        t.score(true),
        GpTrackScore {
            correct: vec![],
            fooled_everyone: false,
            points: vec![(A, GP_POINTS_PER_LIKE)],
        }
    );
}

/// The game end of it: a song cut short is revealed as a song, keeps what was
/// cast on it, and the round's results -- derived again from the song as it
/// stands -- agree with the reveal.
#[test]
fn a_song_cut_short_keeps_its_guesses_and_likes_and_the_results_agree() {
    let data = data();
    game_with_reveal(&data, &["p1"], None, GpReveal::Song);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let order: Vec<UserId> = game(&data).rounds[0]
        .tracks
        .iter()
        .map(|t| t.submitter)
        .collect();
    let other = |s: UserId| if s == A { B } else { A };

    // Song 0: guessed right and liked, then the stream died.
    data.gp_record_guess(G, 0, 0, other(order[0]), "g".into(), order[0])
        .unwrap();
    data.gp_toggle_like(G, 0, 0, other(order[0]), "g".into())
        .unwrap();
    let res = data.gp_cut_short_and_advance(G, 0, 0, NOW).unwrap();
    assert!(!res.failed, "it played; the reveal must not say otherwise");
    assert_eq!(res.correct, vec![other(order[0])]);
    assert_eq!(res.likes, 1);
    let paid = |who: UserId, res: &GpTrackResult| {
        res.scores
            .iter()
            .find(|(id, _)| *id == who)
            .map(|(_, p)| *p)
            .unwrap_or(0)
    };
    assert_eq!(paid(other(order[0]), &res), GP_POINTS_CORRECT);
    assert_eq!(paid(order[0], &res), GP_POINTS_PER_LIKE);

    // Song 1: nobody guessed it, then the stream died.
    let res = data.gp_cut_short_and_advance(G, 0, 1, NOW).unwrap();
    assert!(!res.fooled_everyone, "too little played to fool anyone");
    let round = res.round.expect("the round's last song");
    assert!(!round.songs[0].failed && !round.songs[1].failed);
    assert_eq!(round.songs[0].correct, vec![other(order[0])]);
    assert!(!round.songs[1].fooled_everyone);
    assert_eq!(
        game(&data).rounds[0].tracks[1].played,
        GpPlayed::CutShort,
        "kept on the song, so a later derivation agrees"
    );
}

/// The round's last reveal carries the round summed up: every song, what
/// the round paid, and the board after it. Earlier reveals carry nothing.
/// Per-song reveals here, so each song's reveal can be checked as it goes;
/// the held reveal's results are covered by `a_held_reveal_*` below.
#[test]
fn the_last_song_of_a_round_carries_the_rounds_results() {
    let data = data();
    game_with_reveal(&data, &["p1", "p2"], None, GpReveal::Song);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let order: Vec<UserId> = game(&data).rounds[0]
        .tracks
        .iter()
        .map(|t| t.submitter)
        .collect();
    let before = game(&data).sorted_scores();

    // Song 0: everyone else guesses it, one like. Song 1: nobody does.
    // Song 2: never played.
    for u in [A, B, C].into_iter().filter(|u| *u != order[0]) {
        data.gp_record_guess(G, 0, 0, u, "n".into(), order[0])
            .unwrap();
    }
    let liker = [A, B, C].into_iter().find(|u| *u != order[0]).unwrap();
    data.gp_toggle_like(G, 0, 0, liker, "n".into()).unwrap();
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert!(res.round.is_none(), "not the last song");
    assert!(!res.held);
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert!(res.round.is_none());
    let res = data.gp_fail_and_advance(G, 0, 2, NOW).unwrap();
    let round = res.round.expect("the last song carries the results");
    assert!(matches!(res.next, GpNext::Window(_)));

    assert_eq!((round.round_idx, round.total_rounds), (0, 2));
    assert_eq!(round.prompt, "p1");
    assert!(round.guessable);
    assert_eq!(round.songs.len(), 3);
    let s0 = &round.songs[0];
    assert_eq!(s0.submitter, order[0]);
    let mut guessers: Vec<UserId> = [A, B, C].into_iter().filter(|u| *u != order[0]).collect();
    guessers.sort_unstable();
    assert_eq!(s0.correct, guessers);
    assert!(!s0.fooled_everyone);
    assert_eq!(s0.likes, 1);
    assert!(!s0.failed);
    let s1 = &round.songs[1];
    assert_eq!(s1.submitter, order[1]);
    assert!(s1.correct.is_empty());
    assert!(s1.fooled_everyone);
    let s2 = &round.songs[2];
    assert!(s2.failed);
    assert!(!s2.fooled_everyone, "an unheard song fools nobody");

    // What the round paid is exactly the change in the totals.
    let after = game(&data).sorted_scores();
    let paid: HashMap<UserId, u32> = round.points.iter().copied().collect();
    for (id, total) in &after {
        let was = before
            .iter()
            .find(|(i, _)| i == id)
            .map(|(_, p)| *p)
            .unwrap_or(0);
        assert_eq!(total - was, paid.get(id).copied().unwrap_or(0), "{id}");
    }
    assert!(
        round.points.iter().all(|(_, p)| *p > 0),
        "only players who took something"
    );
    assert_eq!(round.points[0].1, GP_POINTS_CORRECT + GP_POINTS_FOOLED_ALL);
    assert_eq!(round.scores, after);

    // The last round's results come with the finish.
    submit(&data, A, "alice", "a2");
    submit(&data, B, "bob", "b2");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    data.gp_reveal_and_advance(G, 1, 0, NOW).unwrap();
    let res = data.gp_reveal_and_advance(G, 1, 1, NOW).unwrap();
    assert!(matches!(res.next, GpNext::Finished(_)));
    assert_eq!(res.round.unwrap().round_idx, 1);
}

/// With the reveal held to the end of the round, a song's end names nobody
/// and moves no visible score: the totals still carry the round's payout,
/// and showing them would say who guessed right and who fooled the room.
#[test]
fn a_held_reveal_names_nobody_and_moves_no_visible_score() {
    let data = data();
    game_with_reveal(&data, &["p1", "p2"], None, GpReveal::Round);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    submit(&data, C, "carol", "c");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let s0 = game(&data).rounds[0].tracks[0].submitter;
    let guesser = [A, B, C].into_iter().find(|u| *u != s0).unwrap();
    data.gp_record_guess(G, 0, 0, guesser, "n".into(), s0)
        .unwrap();
    data.gp_toggle_like(G, 0, 0, guesser, "n".into()).unwrap();

    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert!(res.held);
    assert!(res.scores.iter().all(|(_, p)| *p == 0), "{:?}", res.scores);
    let g = game(&data);
    assert!(g.scores.values().sum::<u32>() > 0, "paid, just not shown");
    assert!(g.visible_scores().iter().all(|(_, p)| *p == 0));
    assert!(g.sorted_scores().iter().any(|(_, p)| *p > 0));
    // `/gp status` shows the same held-back board.
    let GpStatus::Playing { scores, .. } = data.gp_status(G).unwrap() else {
        panic!("playing");
    };
    assert!(scores.iter().all(|(_, p)| *p == 0));

    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&res)))).unwrap();
    let desc = v["description"].as_str().unwrap();
    assert!(desc.contains(GP_REVEAL_HELD), "{desc}");
    assert!(!desc.contains("<@"), "must name nobody: {desc}");
    assert!(!desc.contains(GP_REVEAL), "{desc}");
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 1, "likes only, no scoreboard: {fields:?}");
    assert_eq!(fields[0]["name"], GP_LIKES);
    assert_eq!(fields[0]["value"], "1");

    // A song that never played, held: says so, still names nobody.
    let res = data.gp_fail_and_advance(G, 0, 1, NOW).unwrap();
    assert!(res.held && res.failed);
    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&res)))).unwrap();
    assert!(!serde_json::to_string(&v).unwrap().contains("<@"));
    assert_eq!(v["fields"][0]["name"], GP_TRACK_FAILED);

    // The round's end is the reveal: the results carry names and totals, and
    // from then on the board is whole again.
    let res = data.gp_reveal_and_advance(G, 0, 2, NOW).unwrap();
    let round = res.round.unwrap();
    assert!(round.scores.iter().any(|(_, p)| *p > 0));
    assert_eq!(round.scores, game(&data).sorted_scores());
    assert_eq!(game(&data).visible_scores(), game(&data).sorted_scores());
    let GpStatus::Submitting { scores, .. } = data.gp_status(G).unwrap() else {
        panic!("submitting");
    };
    assert!(scores.iter().any(|(_, p)| *p > 0));
}

/// A host may turn the round's results off and have the game as it was:
/// each song's reveal and nothing summing them up. Not with the reveal held
/// to the round's end, though -- then the results are the reveal.
#[test]
fn round_results_can_be_turned_off_unless_they_are_the_reveal() {
    for (reveal, expect_results) in [(GpReveal::Song, false), (GpReveal::Round, true)] {
        let data = data();
        game_with_settings(&data, &["p1"], None, reveal, false);
        submit(&data, A, "alice", "a");
        submit(&data, B, "bob", "b");
        data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
        data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
        let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
        assert!(matches!(res.next, GpNext::Finished(_)));
        assert_eq!(res.round.is_some(), expect_results, "{reveal:?}");
    }
}

/// In the default game the visible board is the board; nothing is held.
#[test]
fn the_default_reveal_is_held_to_the_round() {
    // `/gp start` without `reveal:` is `unwrap_or_default()`; the tests'
    // `game_with` starts the same game.
    assert_eq!(GpReveal::default(), GpReveal::Round);
    let data = data();
    game_with(&data, &["p1"]);
    assert_eq!(game(&data).reveal, GpReveal::Round);
}

#[test]
fn a_round_owes_its_results_until_they_are_marked_posted() {
    let data = data();
    game_with(&data, &["p1", "p2"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    // Mid-round nothing is owed: the round has not ended.
    assert!(game(&data).unposted_results().is_empty());
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert!(res.round.is_some(), "the round's results go out now");
    // The snapshot has moved the game on; until the post is marked, a
    // resume would owe round 0 its results.
    assert_eq!(game(&data).current_round, 1);
    assert_eq!(game(&data).unposted_results(), vec![0]);
    data.gp_mark_results_posted(G, 0);
    assert!(game(&data).rounds[0].results_posted);
    assert!(game(&data).unposted_results().is_empty());
    // Out of range is ignored, not a panic.
    data.gp_mark_results_posted(G, 9);
    data.gp_mark_results_posted(GuildId::new(2), 0);
}

#[test]
fn a_game_without_results_and_a_skipped_round_owe_nothing() {
    // Results off and a per-song reveal: there is no embed to owe.
    let data = data();
    game_with_settings(&data, &["p1", "p2"], None, GpReveal::Song, false);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    let res = data.gp_reveal_and_advance(G, 0, 1, NOW).unwrap();
    assert!(res.round.is_none());
    assert!(game(&data).unposted_results().is_empty());

    // A round nobody submitted to ends at the close with nothing to sum up.
    let empty = self::data();
    game_with(&empty, &["p1", "p2"]);
    let closed = empty.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert!(matches!(closed.next, GpNext::Window(_)));
    assert_eq!(game(&empty).current_round, 1);
    assert!(game(&empty).unposted_results().is_empty());
}

#[test]
fn a_song_reveal_shows_the_running_total() {
    let data = data();
    game_with_reveal(&data, &["p1"], None, GpReveal::Song);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    assert!(!res.held);
    assert!(res.scores.iter().any(|(_, p)| *p > 0), "fooled everyone");
    assert_eq!(res.scores, game(&data).sorted_scores());
    assert_eq!(game(&data).visible_scores(), game(&data).sorted_scores());
}

#[test]
fn round_results_embed_json() {
    let song = |submitter, title: &str, correct: Vec<UserId>| GpSongResult {
        submitter,
        title: title.into(),
        correct,
        fooled_everyone: false,
        likes: 2,
        played_full: false,
        failed: false,
    };
    let r = GpRoundResult {
        wrong_prompt: None,
        round_idx: 1,
        total_rounds: 5,
        prompt: "Cry song.".into(),
        guessable: true,
        songs: vec![
            song(A, "one", vec![B, C]),
            GpSongResult {
                fooled_everyone: true,
                played_full: true,
                ..song(B, "two", vec![])
            },
            GpSongResult {
                failed: true,
                ..song(C, "three", vec![A])
            },
        ],
        points: vec![(B, 250), (C, 100), (A, 20)],
        scores: vec![(B, 400), (A, 300), (C, 100)],
    };
    let v = serde_json::to_value(embed_of(gp_round_results_embed(&GpRoundView::from(&r)))).unwrap();
    assert_eq!(
        v["title"],
        format!("{GP_ROUND_TITLE} 2/5 {GP_RESULTS_TITLE}")
    );
    let desc = v["description"].as_str().unwrap();
    let lines: Vec<&str> = desc.lines().collect();
    assert_eq!(lines[0], "**Cry song.**");
    assert_eq!(
        lines[2],
        format!("1. **one** · <@100> · {GP_RESULTS_GUESSED_BY} <@200>, <@300> · 👍 2")
    );
    assert_eq!(
        lines[3],
        format!(
            "2. **two** · <@200> · {GP_RESULTS_GUESSED_BY} {GP_NOBODY_GUESSED} · 👍 2 · {GP_FOOLED_EVERYONE} · {GP_FULL_SONG}"
        )
    );
    assert_eq!(
        lines[4],
        format!("3. **three** · <@300> · {GP_TRACK_FAILED}")
    );
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0]["name"], GP_RESULTS_THIS_ROUND);
    assert_eq!(
        fields[0]["value"],
        "1. <@200> — +250\n2. <@300> — +100\n3. <@100> — +20"
    );
    assert_eq!(fields[1]["name"], GP_SCOREBOARD);
    assert_eq!(
        fields[1]["value"],
        "1. <@200> — 400\n2. <@100> — 300\n3. <@300> — 100"
    );

    // A one-song round has no guessing to report, and nobody may have scored.
    let solo = GpRoundResult {
        guessable: false,
        songs: vec![song(A, "only", vec![])],
        points: vec![],
        ..r.clone()
    };
    let v =
        serde_json::to_value(embed_of(gp_round_results_embed(&GpRoundView::from(&solo)))).unwrap();
    let desc = v["description"].as_str().unwrap();
    assert!(!desc.contains(GP_RESULTS_GUESSED_BY), "{desc}");
    assert!(desc.contains("**only** · <@100> · 👍 2"), "{desc}");
    assert_eq!(v["fields"][0]["value"], GP_RESULTS_NOBODY_SCORED);

    // A full room: 25 songs each guessed by the other 24 is more mentions
    // than a description holds, so the guessers are counted instead.
    let ids: Vec<UserId> = (1..=25).map(|i| UserId::new(1_000_000_000 + i)).collect();
    let big = GpRoundResult {
        songs: ids
            .iter()
            .map(|id| {
                song(
                    *id,
                    "a song with a fairly long title",
                    ids.iter().copied().filter(|o| o != id).collect(),
                )
            })
            .collect(),
        ..r
    };
    let v =
        serde_json::to_value(embed_of(gp_round_results_embed(&GpRoundView::from(&big)))).unwrap();
    let desc = v["description"].as_str().unwrap();
    assert!(desc.chars().count() <= DESCRIPTION_MAX, "{}", desc.len());
    assert!(
        desc.contains(&format!("24 {GP_RESULTS_GUESSED_COUNT}")),
        "{desc}"
    );
    assert_eq!(desc.lines().count(), 27, "every song is still there");
}

#[test]
fn custom_ids() {
    assert_eq!(
        parse_custom_id("gp:g:1:0:0"),
        Some((GpComponent::Guess, GuildId::new(1), 0, 0))
    );
    assert_eq!(
        parse_custom_id("gp:l:1:2:7"),
        Some((GpComponent::Like, GuildId::new(1), 2, 7))
    );
    assert_eq!(
        parse_custom_id(&gp_custom_id(GpComponent::Guess, G, 3, 4)),
        Some((GpComponent::Guess, G, 3, 4))
    );
    assert_eq!(parse_custom_id("gp:x:1:0:0"), None);
    assert_eq!(parse_custom_id("gp:g:0:0:0"), None);
    assert_eq!(parse_custom_id("gp:g:1:0"), None);
    assert_eq!(parse_custom_id("gp:g:1:0:0:9"), None);
    assert_eq!(parse_custom_id("gp:1:0"), None, "the v1 shape is rejected");
    assert_eq!(parse_custom_id("song_select"), None);
}

/// The controls as Discord will receive them: a string select (only when
/// guessable) and a 👍 button, each in its own action row.
#[test]
fn components_json() {
    let players = vec![(B, "bob".to_string()), (A, "alice".to_string())];
    let rows = rows_of(gp_components(
        &G.to_ref(),
        1,
        2,
        &user_players(&players),
        true,
    ));
    assert_eq!(rows.len(), 2);
    let v = serde_json::to_value(&rows).unwrap();
    let menu = &v[0]["components"][0];
    assert_eq!(menu["custom_id"], "gp:g:1:1:2");
    assert_eq!(menu["placeholder"], GP_SELECT_PLACEHOLDER);
    assert_eq!(menu["min_values"], 1);
    assert_eq!(menu["max_values"], 1);
    let options = menu["options"].as_array().unwrap();
    assert_eq!(options.len(), 2);
    assert_eq!(options[0]["label"], "bob");
    assert_eq!(options[0]["value"], "200");
    let button = &v[1]["components"][0];
    assert_eq!(button["custom_id"], "gp:l:1:1:2");
    assert_eq!(button["label"], GP_LIKE_LABEL);
    assert_eq!(button["emoji"]["name"], "👍");
    assert_eq!(button["style"], 2, "secondary");

    // Not guessable: only the like button.
    let rows = rows_of(gp_components(
        &G.to_ref(),
        0,
        0,
        &user_players(&players),
        false,
    ));
    assert_eq!(rows.len(), 1);
    let v = serde_json::to_value(&rows).unwrap();
    assert_eq!(v[0]["components"][0]["custom_id"], "gp:l:1:0:0");

    // Options are capped at 25.
    let many: Vec<(UserId, String)> = (1..=40u64)
        .map(|i| (UserId::new(i), format!("u{i}")))
        .collect();
    let v = serde_json::to_value(rows_of(gp_components(
        &G.to_ref(),
        0,
        0,
        &user_players(&many),
        true,
    )))
    .unwrap();
    assert_eq!(
        v[0]["components"][0]["options"].as_array().unwrap().len(),
        GP_MAX_PLAYERS
    );
}

#[test]
fn prompt_embeds_json() {
    let opened = GpWindowOpened {
        wrong_prompt: false,
        round_idx: 1,
        total_rounds: 3,
        prompt: "What song do you cry to?".into(),
        category: None,
        closes_at: NOW,
        timer_secs: TIMER,
        generation: 4,
        text_channel: TC,
    };
    let v = serde_json::to_value(embed_of(gp_prompt_embed(&GpPromptView::from(&opened)))).unwrap();
    assert_eq!(v["title"], format!("{GP_ROUND_TITLE} 2/3"));
    assert_eq!(v["description"], "**What song do you cry to?**");
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields[0]["name"], GP_PROMPT_HOW_TO_TITLE);
    assert_eq!(fields[1]["name"], GP_PROMPT_CLOSES_TITLE);
    assert!(fields[1]["value"]
        .as_str()
        .unwrap()
        .starts_with(&format!("<t:{NOW}:R>")));

    let closed = GpWindowClosed {
        wrong_prompt: false,
        round_idx: 1,
        total_rounds: 3,
        prompt: "p".into(),
        category: None,
        prompt_message: None,
        count: 4,
        dropped: Vec::new(),
        text_channel: TC,
        next: GpNext::Finished(vec![]),
    };
    let v = serde_json::to_value(embed_of(gp_prompt_closed_embed(&GpClosedView::from(
        &closed,
    ))))
    .unwrap();
    let desc = v["description"].as_str().unwrap();
    assert!(
        desc.contains(&format!("{GP_WINDOW_CLOSED} 4 {GP_WINDOW_CLOSED_SONGS}")),
        "{desc}"
    );
    let empty = GpWindowClosed { count: 0, ..closed };
    let v = serde_json::to_value(embed_of(gp_prompt_closed_embed(&GpClosedView::from(
        &empty,
    ))))
    .unwrap();
    assert!(v["description"].as_str().unwrap().contains(GP_WINDOW_EMPTY));

    // With a category to show, it sits above the prompt, open and closed.
    let tagged = GpWindowOpened {
        category: Some(GpCategory::Car),
        ..opened
    };
    let v = serde_json::to_value(embed_of(gp_prompt_embed(&GpPromptView::from(&tagged)))).unwrap();
    assert_eq!(
        v["description"],
        "🚗 Car / Driving\n**What song do you cry to?**"
    );
    let tagged = GpWindowClosed {
        category: Some(GpCategory::Car),
        ..empty
    };
    let v = serde_json::to_value(embed_of(gp_prompt_closed_embed(&GpClosedView::from(
        &tagged,
    ))))
    .unwrap();
    assert!(v["description"]
        .as_str()
        .unwrap()
        .starts_with("🚗 Car / Driving\n**p**\n\n"));

    let w = GpWindowWarning {
        round_idx: 0,
        total_rounds: 1,
        prompt: "p".into(),
        count: 2,
        closes_at: NOW,
        text_channel: TC,
    };
    let text = gp_warning_text(&w);
    assert!(text.starts_with(GP_WINDOW_WARNING));
    assert!(text.contains(&format!("<t:{NOW}:R>")));
}

/// The song message must show the prompt and the track but never a mention.
#[test]
fn track_embed_hides_submitter() {
    let start = GpTrackStart {
        wrong_prompt: false,
        round_idx: 0,
        total_rounds: 2,
        track_idx: 1,
        total_tracks: 3,
        prompt: "Cry song.".into(),
        track: track("secret"),
        players: vec![],
        guessable: true,
        clip: None,
        generation: 1,
        text_channel: TC,
    };
    let v = serde_json::to_value(embed_of(gp_track_embed(&GpSongView::from((&start, G))))).unwrap();
    assert_eq!(
        v["title"],
        format!("{GP_ROUND_TITLE} 1/2 · {GP_SONG_TITLE} 2/3")
    );
    let desc = v["description"].as_str().unwrap();
    assert!(desc.contains("*Cry song.*"), "{desc}");
    assert!(desc.contains("secret"), "{desc}");
    assert!(desc.contains(GP_ROUND_HINT), "{desc}");
    assert!(desc.contains(GP_LIKE_HINT), "{desc}");
    assert!(!desc.contains("<@"), "must not mention anyone: {desc}");

    let solo = GpTrackStart {
        guessable: false,
        ..start
    };
    let desc = serde_json::to_value(embed_of(gp_track_embed(&GpSongView::from((&solo, G)))))
        .unwrap()["description"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!desc.contains(GP_ROUND_HINT), "{desc}");
    assert!(desc.contains(GP_LIKE_HINT), "{desc}");
}

#[test]
fn reveal_embed_json() {
    let res = GpTrackResult {
        wrong_prompt: false,
        round_idx: 0,
        total_rounds: 2,
        track_idx: 0,
        total_tracks: 2,
        prompt: "Cry song.".into(),
        submitter: A,
        title: "song".into(),
        url: "https://example.invalid/song".into(),
        correct: vec![B, C],
        fooled_everyone: false,
        likes: 3,
        played_full: false,
        guessable: true,
        scores: vec![(B, 100), (C, 100), (A, 30)],
        message: None,
        text_channel: TC,
        next: GpNext::Finished(vec![]),
        failed: false,
        held: false,
        round: None,
    };
    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&res)))).unwrap();
    assert_eq!(
        v["title"],
        format!("{GP_ROUND_TITLE} 1/2 · {GP_SONG_TITLE} 1/2")
    );
    let desc = v["description"].as_str().unwrap();
    assert!(desc.contains("*Cry song.*"), "{desc}");
    assert!(
        desc.contains("[**song**](https://example.invalid/song)"),
        "{desc}"
    );
    assert!(desc.contains(&format!("{GP_REVEAL} <@100>")), "{desc}");
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 3, "guessed right, likes, scoreboard");
    assert_eq!(fields[0]["name"], GP_GUESSED_RIGHT);
    assert_eq!(fields[0]["value"], "<@200>, <@300>");
    assert_eq!(fields[1]["name"], GP_LIKES);
    assert_eq!(fields[1]["value"], "3");
    assert_eq!(fields[2]["name"], GP_SCOREBOARD);
    assert_eq!(
        fields[2]["value"],
        "1. <@200> — 100\n2. <@300> — 100\n3. <@100> — 30"
    );

    let fooled = GpTrackResult {
        correct: vec![],
        fooled_everyone: true,
        likes: 0,
        ..res.clone()
    };
    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&fooled)))).unwrap();
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 4);
    assert_eq!(fields[0]["value"], GP_NOBODY_GUESSED);
    assert_eq!(fields[1]["name"], GP_FOOLED_EVERYONE);
    assert_eq!(fields[1]["value"], "<@100>");

    // Not guessable: no guess fields at all.
    let solo = GpTrackResult {
        correct: vec![],
        guessable: false,
        ..res
    };
    let v = serde_json::to_value(embed_of(gp_reveal_embed(&GpRevealView::from(&solo)))).unwrap();
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0]["name"], GP_LIKES);
}

#[test]
fn scoreboard_and_status_embeds_json() {
    let v = serde_json::to_value(embed_of(gp_scoreboard_embed(&[], GP_GAME_OVER))).unwrap();
    assert_eq!(v["title"], GP_GAME_OVER);
    assert_eq!(v["description"], "-");

    let submitting = GpStatus::Submitting {
        host: A,
        round: 1,
        total: 5,
        prompt: "p".into(),
        closes_at: NOW,
        submitted: vec!["alice".into(), "bob".into()],
        scores: vec![(A, 0)],
    };
    let v =
        serde_json::to_value(embed_of(gp_status_embed(&GpStatusView::from(&submitting)))).unwrap();
    assert_eq!(v["title"], format!("{GP_STATUS_SUBMITTING} 1/5"));
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields[0]["value"], "p");
    assert_eq!(fields[1]["value"], "<@100>");
    assert_eq!(fields[2]["value"], format!("<t:{NOW}:R>"));
    assert_eq!(fields[3]["value"], "alice, bob");
    // Titles never appear in status output.
    assert!(!serde_json::to_string(&v).unwrap().contains("watch?v="));

    let playing = GpStatus::Playing {
        round: 2,
        total: 3,
        track: 1,
        tracks: 4,
        prompt: "p".into(),
        guessed: vec![],
        likes: 2,
        scores: vec![(A, 110)],
    };
    let v = serde_json::to_value(embed_of(gp_status_embed(&GpStatusView::from(&playing)))).unwrap();
    assert_eq!(
        v["title"],
        format!("{GP_STATUS_PLAYING} 2/3 · {GP_SONG_TITLE} 1/4")
    );
    let fields = v["fields"].as_array().unwrap();
    assert_eq!(fields[1]["value"], GP_NOBODY_YET);
    assert_eq!(fields[2]["value"], "2");
    assert_eq!(fields[3]["value"], "1. <@100> — 110");
}

/// A round hides the song, and `/nowplaying` names it (the floating status
/// spec, rule 7). The check matches `qualified_name`, so this one entry
/// covers the `np` alias too.
#[test]
fn nowplaying_is_blocked_during_a_game() {
    assert!(GP_BLOCKED_COMMANDS.contains(&"nowplaying"));
}

/// The shop's paid plays queue songs, so a game must refuse them.
#[test]
fn gp_blocks_dedicate_and_jump() {
    assert!(GP_BLOCKED_COMMANDS.contains(&"shop dedicate"));
    assert!(GP_BLOCKED_COMMANDS.contains(&"shop jump"));
}

/// `addto` names the current song, which a round hides, and `play` queues.
#[test]
fn gp_blocks_playlist_addto_and_play() {
    assert!(GP_BLOCKED_COMMANDS.contains(&"playlist addto"));
    assert!(GP_BLOCKED_COMMANDS.contains(&"playlist play"));
}

// --- Playback lease ------------------------------------------------
//
// The primitives (`claim_playback`, `release_playback`, `lock_queue`) have
// their own tests in `music/lease.rs`. These exercise the lease as wired
// into the five places that move `gp_games` in this file.

use crate::gp_persist::GpPersist;
use tokio::sync::mpsc;

/// A `GpData` whose persistence writes land in a channel rather than
/// Postgres. Mirrors `gp_persist::test::recording`.
fn recording() -> (GpData, mpsc::UnboundedReceiver<GpPersist>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let data = GpData {
        gp_games: Arc::default(),
        gp_persist: Some(tx),
        music: test_music_data(),
    };
    (data, rx)
}

/// A minimal game, enough for `gp_restore` to accept.
fn a_game(guild_id: GuildId) -> GpGame {
    GpGame::new(
        guild_id,
        A,
        VC,
        TC,
        nostalgia(),
        prompts(&["p1"]),
        TIMER,
        None,
        GpReveal::default(),
        true,
        NOW,
    )
}

/// Starts a minimal game and asserts it succeeded, so the tests below read
/// as lifecycle rather than setup.
fn start_a_game(data: &GpData, guild_id: GuildId) {
    data.gp_start(
        guild_id,
        A,
        "alice".into(),
        VC,
        TC,
        nostalgia(),
        prompts(&["p1"]),
        TIMER,
        None,
        GpReveal::default(),
        true,
        NOW,
    )
    .expect("gp_start should succeed");
}

/// The lease and the games map must agree after EVERY game-lifecycle method.
/// This is the regression guard for the drift the co-location design exists
/// to prevent: a lease that outlives its game wedges /play forever, with no
/// game left to end.
fn assert_lease_agrees(data: &GpData, guild_id: GuildId) {
    let has_game = data.gp_games.contains_key(&guild_id);
    let owned = data.music.playback_owner(guild_id) == PlaybackOwner::Game;
    assert_eq!(
        has_game, owned,
        "gp_games says {has_game} but the lease says {owned} for {guild_id}"
    );
}

#[test]
fn gp_start_claims_playback() {
    let (data, _rx) = recording();
    assert_lease_agrees(&data, G);
    start_a_game(&data, G);
    assert_eq!(data.music.playback_owner(G), PlaybackOwner::Game);
    assert_lease_agrees(&data, G);
}

#[test]
fn gp_remove_releases_playback() {
    let (data, _rx) = recording();
    start_a_game(&data, G);
    data.gp_remove(G);
    assert_eq!(data.music.playback_owner(G), PlaybackOwner::Free);
    assert_lease_agrees(&data, G);
}

#[test]
fn gp_remove_if_parked_releases_only_when_it_removes() {
    let (data, _rx) = recording();
    start_a_game(&data, G);

    // Not parked: nothing is removed, so nothing is released.
    assert!(!data.gp_remove_if_parked(G));
    assert_eq!(data.music.playback_owner(G), PlaybackOwner::Game);
    assert_lease_agrees(&data, G);

    data.gp_park_for_end(G, A, true).expect("park");
    assert!(data.gp_remove_if_parked(G));
    assert_eq!(data.music.playback_owner(G), PlaybackOwner::Free);
    assert_lease_agrees(&data, G);
}

#[test]
fn gp_restore_claims_playback() {
    let (data, _rx) = recording();
    let game = a_game(G);
    assert!(data.gp_restore(G, game));
    assert_eq!(data.music.playback_owner(G), PlaybackOwner::Game);
    assert_lease_agrees(&data, G);
}

/// `gp_restore` returns false when `/gp start` got there first. This guards
/// the `Entry::Occupied` arm only: it must never claim, release, or
/// otherwise disturb the lease the running game already holds.
///
/// 🪤 It does NOT exercise the Vacant-arm claim -- it structurally cannot
/// reach that branch. `gp_restore_claims_playback` covers that, and does
/// fail without the claim line.
#[test]
fn restoring_over_a_live_game_leaves_the_lease_alone() {
    let (data, _rx) = recording();
    start_a_game(&data, G);
    assert!(!data.gp_restore(G, a_game(G)));
    assert_lease_agrees(&data, G);
}

// ------------------------------------------------------------------
// Cards and the shared formatter
// ------------------------------------------------------------------

fn cx() -> RenderCx {
    RenderCx {
        now_unix: NOW,
        embed_links: true,
    }
}

fn embed_json(r: &Rendered) -> serde_json::Value {
    serde_json::to_value(crack_common::discord::first_embed(r).expect("an embed")).unwrap()
}

fn description(r: &Rendered) -> String {
    embed_json(r)["description"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn title_of(r: &Rendered) -> String {
    embed_json(r)["title"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn field_value(r: &Rendered, name: &str) -> String {
    embed_json(r)["fields"]
        .as_array()
        .and_then(|fs| fs.iter().find(|f| f["name"] == name))
        .and_then(|f| f["value"].as_str())
        .unwrap_or_else(|| panic!("no field {name}"))
        .to_string()
}

fn round_result(title: &str) -> GpRoundResult {
    GpRoundResult {
        wrong_prompt: None,
        round_idx: 0,
        total_rounds: 3,
        prompt: "p".into(),
        guessable: false,
        songs: vec![GpSongResult {
            submitter: B,
            title: title.into(),
            correct: vec![],
            fooled_everyone: false,
            likes: 0,
            played_full: false,
            failed: false,
        }],
        points: vec![],
        scores: vec![],
    }
}

#[test]
fn every_card_renders_through_the_one_renderer() {
    let line: CrackedMessage = GpCard::Line("hello".into()).into();
    let r = render(&line, &cx());
    assert_eq!(r.content.as_deref(), Some("hello"));
    assert!(
        r.cards.is_empty(),
        "a line is plain text, as /gp sends it today"
    );
    assert_eq!(line.to_string(), "hello");

    let round = format!("{GP_ROUND_TITLE} 1/3");
    let go = |card: GpCard| render(&card.into(), &cx());

    let rules = go(GpCard::Rules);
    assert_eq!(title_of(&rules), GP_TITLE);

    let status = go(GpCard::Status(
        (&GpStatus::Submitting {
            host: A,
            round: 1,
            total: 3,
            prompt: "p".into(),
            closes_at: NOW,
            submitted: vec![],
            scores: vec![],
        })
            .into(),
    ));
    assert!(title_of(&status).starts_with(GP_STATUS_SUBMITTING));

    let prompt = go(GpCard::Prompt(
        (&GpWindowOpened {
            wrong_prompt: false,
            round_idx: 0,
            total_rounds: 3,
            prompt: "p".into(),
            category: None,
            closes_at: NOW,
            timer_secs: 60,
            generation: 1,
            text_channel: TC,
        })
            .into(),
    ));
    assert_eq!(title_of(&prompt), round);
    assert!(prompt.rows.is_empty());
    assert!(!field_value(&prompt, GP_PROMPT_HOW_TO_TITLE).is_empty());
    assert!(!description(&prompt).contains(GP_WINDOW_EMPTY));

    let closed = go(GpCard::PromptClosed(
        (&GpWindowClosed {
            wrong_prompt: false,
            round_idx: 0,
            total_rounds: 3,
            prompt: "p".into(),
            category: None,
            prompt_message: None,
            count: 0,
            dropped: Vec::new(),
            text_channel: TC,
            next: GpNext::Finished(vec![]),
        })
            .into(),
    ));
    assert_eq!(title_of(&closed), round);
    assert!(description(&closed).contains(GP_WINDOW_EMPTY));

    let results = go(GpCard::RoundResults((&round_result("Song")).into()));
    assert_eq!(title_of(&results), format!("{round} {GP_RESULTS_TITLE}"));
    assert!(title_of(&results).ends_with(GP_RESULTS_TITLE));
}

#[test]
fn status_names_are_escaped_and_the_prompt_is_not() {
    let status = |names: Vec<String>| {
        [
            GpStatus::Submitting {
                host: A,
                round: 1,
                total: 2,
                prompt: "a *loud* one".into(),
                closes_at: NOW,
                submitted: names.clone(),
                scores: vec![],
            },
            GpStatus::Playing {
                round: 1,
                total: 2,
                track: 1,
                tracks: 2,
                prompt: "a *loud* one".into(),
                guessed: names,
                likes: 0,
                scores: vec![],
            },
        ]
    };
    let [submitting, playing] = status(vec!["*bob*".into()]);
    let submitting = render(&GpCard::Status((&submitting).into()).into(), &cx());
    let playing = render(&GpCard::Status((&playing).into()).into(), &cx());
    assert!(field_value(&submitting, GP_STATUS_SUBMITTED).contains("\\*bob\\*"));
    assert!(field_value(&playing, GP_STATUS_GUESSED).contains("\\*bob\\*"));
    for r in [&submitting, &playing] {
        assert_eq!(field_value(r, GP_STATUS_PROMPT), "a *loud* one");
    }
}

#[test]
fn the_results_line_caps_a_long_title() {
    let results = render(
        &GpCard::RoundResults((&round_result(&"a".repeat(300))).into()).into(),
        &cx(),
    );
    let d = description(&results);
    assert!(
        d.contains(&format!("**{}…**", "a".repeat(GP_TITLE_MAX))),
        "{d}"
    );
    assert!(!d.contains(&"a".repeat(GP_TITLE_MAX + 1)), "{d}");
}

#[test]
fn a_song_carries_its_controls_and_a_reveal_carries_none() {
    let data = data();
    let start = playing_with_title(&data, "Song", GpReveal::Song);
    let song = render_card(&GpCard::Song((&start, G).into()), &cx());
    assert!(!song.rows.is_empty(), "the 👍 row at least");
    let res = data
        .gp_reveal_and_advance(G, 0, 0, NOW)
        .expect("the song was playing");
    let reveal = render_card(&GpCard::Reveal((&res).into()), &cx());
    assert!(reveal.rows.is_empty(), "the reveal takes the dropdown away");
    assert!(!reveal.cards.is_empty());
}

#[test]
fn a_lost_games_scoreboard_leads_with_the_line() {
    let r = render_card(
        &GpCard::Scoreboard {
            scores: user_refs(&[(A, 3)]),
            title: GP_SCOREBOARD,
            lead: Some(GP_LOST),
        },
        &cx(),
    );
    assert_eq!(r.content.as_deref(), Some(GP_LOST));
    assert_eq!(embed_json(&r)["title"], GP_SCOREBOARD);
}

#[test]
fn a_title_with_markdown_shows_literally_everywhere() {
    let raw = "*NSYNC_`x` @everyone";
    let escaped = "\\*NSYNC\\_\\`x\\` \\@everyone";
    let data = data();
    let start = playing_with_title(&data, raw, GpReveal::Round);
    let song = render_card(&GpCard::Song((&start, G).into()), &cx());
    assert!(
        description(&song).contains(escaped),
        "song: {}",
        description(&song)
    );
    let res = data.gp_reveal_and_advance(G, 0, 0, NOW).unwrap();
    let reveal = render_card(&GpCard::Reveal((&res).into()), &cx());
    assert!(
        description(&reveal).contains(escaped),
        "reveal: {}",
        description(&reveal)
    );
    let results = render_card(
        &GpCard::RoundResults((&res.round.expect("the round's last song posts results")).into()),
        &cx(),
    );
    assert!(
        description(&results).contains(escaped),
        "results: {}",
        description(&results)
    );
}

#[test]
fn a_long_title_is_capped_and_a_real_one_is_not() {
    let data = data();
    let long = "a".repeat(300);
    let start = playing_with_title(&data, &long, GpReveal::Song);
    let d = description(&render_card(&GpCard::Song((&start, G).into()), &cx()));
    // The test track's URL carries the title too, so look at the link text only.
    assert!(
        d.contains(&format!("[**{}…**]", "a".repeat(GP_TITLE_MAX))),
        "{d}"
    );

    let data = self::data();
    // YouTube's own limit, spelled out so lowering the cap fails here.
    let real = "b".repeat(100);
    let start = playing_with_title(&data, &real, GpReveal::Song);
    let d = description(&render_card(&GpCard::Song((&start, G).into()), &cx()));
    assert!(d.contains(&format!("[**{real}**]")), "{d}");
}

/// A neutral card as the embed Discord receives, for the JSON assertions.
// Test helper: turns neutral output into the builders Discord receives, for JSON pins.
#[allow(clippy::disallowed_types)]
fn embed_of(card: crack_model::Card) -> ::serenity::builder::CreateEmbed<'static> {
    crack_common::discord::embed(&card)
}

/// Neutral rows as the components Discord receives.
// Test helper: turns neutral output into the builders Discord receives, for JSON pins.
#[allow(clippy::disallowed_types)]
fn rows_of(rows: Vec<crack_model::Row>) -> Vec<::serenity::builder::CreateComponent<'static>> {
    crack_common::discord::action_rows(&rows)
}

/// A card as Discord receives it: content, embed and components, each as the
/// JSON serenity writes.
fn wire(r: &Rendered) -> (String, String, String) {
    (
        r.content.clone().unwrap_or_default(),
        serde_json::to_string(&crack_common::discord::first_embed(r)).unwrap(),
        serde_json::to_string(&crack_common::discord::action_rows(&r.rows)).unwrap(),
    )
}

/// Every gp card shape that carries a control or a field, pinned at the base
/// (7c7ddd3b) before `/gp` moved onto neutral cards.
#[test]
fn gp_cards_render_as_before() {
    let data = data();
    let mut start = playing_with_title(&data, "Song", GpReveal::Song);
    start.players = vec![(A, "alice".to_string()), (B, "bob".to_string())];
    start.guessable = true;
    let res = data
        .gp_reveal_and_advance(G, 0, 0, NOW)
        .expect("the song was playing");
    let status = GpStatus::Playing {
        round: 1,
        total: 3,
        track: 2,
        tracks: 4,
        prompt: "What song?".into(),
        guessed: vec!["alice".into()],
        likes: 2,
        scores: vec![(A, 3)],
    };
    let cards = vec![
        ("rules", GpCard::Rules),
        ("status", GpCard::Status((&status).into())),
        ("song", GpCard::Song((&start, G).into())),
        ("reveal", GpCard::Reveal((&res).into())),
        (
            "scoreboard",
            GpCard::Scoreboard {
                scores: user_refs(&[(A, 3)]),
                title: GP_SCOREBOARD,
                lead: Some(GP_LOST),
            },
        ),
        ("line", GpCard::Line("hello".into())),
    ];
    // (name, content, embed, components), captured at the base (7c7ddd3b).
    // The two picker entries differ from the base in one way, by controller
    // ruling P3: an unpicked option no longer writes `"default":false`. Discord
    // reads a missing `default` as false, so the picker behaves the same. Every
    // other byte is the base's, apart from the Save button added to the song (#592).
    let expected: [(&str, &str, &str, &str); 6] = [
        (
            "rules",
            r##""##,
            r##"{"title":"🎭 Aux Anonymous","type":"rich","description":"The host picks where the prompts come from: one category, several ticked from a menu, or 🎲 Random (the default), which takes each round's prompt from a different category. Each round the bot posts a prompt and everyone in the voice channel secretly submits a song for it. The songs then play one by one: guess whose is whose, and 👍 the ones you like. Submitters are revealed at the end of each round (or, with `reveal:song`, as each song ends), and every round ends with its results: each song, whose it was, who got it, and the scores.\n\n**How to play**\n• `/aa start` — open a game in your voice channel: pick the mode, change the settings (default 5 rounds, 3 minutes to submit) and press **Start**. `results:false` skips the round-results embed\n• `/aa submit <song>` — your song for the current prompt; only you see the reply; submitting again replaces it\n• The window closes on the timer, as soon as everyone still playing is in, or when the host runs `/aa close`. Send no song and the next rounds don't wait for you; `/aa submit` or `/aa join` brings you back\n• While a song plays: pick who submitted it from the dropdown (you can change your pick until it ends) and tap 👍 if you like it\n• `/aa skip` — host ends the current song · `/aa voteskip` — a majority ends it, or pulls it outright if it is your own (votes are anonymous) · `/aa votefull` — a majority hears it in full · `/aa status` — where things stand · `/aa end` — abort\n• You need to be in the game's voice channel, and to have submitted a song, to guess, 👍 or vote\n\n**Scoring:** +100 for a correct guess · +100 if nobody guesses you · +10 for every 👍 your song gets · +50 if the room votes to hear your song in full. Up to 25 people per round.\n\nBy default each song plays as a 45-second clip starting 30 seconds in, so a round moves; the clip menu can play them whole, and `/aa start clip_start:…` moves where the clip starts.","color":1165952}"##,
            r##"[]"##,
        ),
        (
            "status",
            r##""##,
            r##"{"title":"🎭 Round 1/3 · Song 2/4","type":"rich","color":7506394,"fields":[{"name":"Prompt","value":"What song?","inline":false},{"name":"Guessed this song","value":"alice","inline":false},{"name":"👍 Likes","value":"2","inline":true},{"name":"Scores","value":"1. <@100> — 3","inline":false}]}"##,
            r##"[]"##,
        ),
        (
            "song",
            r##""##,
            r##"{"title":"🎭 Round 1/1 · Song 1/1","type":"rich","description":"*only*\n\n[**Song**](https://www.youtube.com/watch?v=Song)\n\nWhose song is this? Pick a name below — you can change your pick until it ends.\nTap 👍 if you like it (+10 to whoever submitted it).","color":7506394}"##,
            r##"[{"type":1,"components":[{"custom_id":"gp:g:1:0:0","placeholder":"Whose song is this?","min_values":1,"max_values":1,"type":3,"options":[{"label":"alice","value":"100"},{"label":"bob","value":"200"}]}]},{"type":1,"components":[{"style":2,"type":2,"custom_id":"gp:l:1:0:0","label":"Like","emoji":{"name":"👍"},"disabled":false},{"style":2,"type":2,"custom_id":"gp:s:1:0:0","label":"Save","emoji":{"name":"💾"},"disabled":false}]}]"##,
        ),
        (
            "reveal",
            r##""##,
            r##"{"title":"🎭 Round 1/1 · Song 1/1","type":"rich","description":"*only*\n\n[**Song**](https://www.youtube.com/watch?v=Song)\n\n🎉 It was <@200>","color":2067276,"fields":[{"name":"👍 Likes","value":"0","inline":true},{"name":"🏆 Scoreboard","value":"1. <@100> — 0\n2. <@200> — 0","inline":false}]}"##,
            r##"[]"##,
        ),
        (
            "scoreboard",
            r##"💤 A game was running when the bot went down and could not be picked up again. Here is the scoreboard as it stood."##,
            r##"{"title":"🏆 Scoreboard","type":"rich","description":"1. <@100> — 3","color":15844367}"##,
            r##"[]"##,
        ),
        ("line", r##"hello"##, r##"null"##, r##"[]"##),
    ];
    assert_eq!(cards.len(), expected.len());
    for ((name, card), (pin, content, embed, components)) in cards.into_iter().zip(expected) {
        assert_eq!(name, pin);
        let (c, e, k) = wire(&render_card(&card, &cx()));
        assert_eq!(c, content, "{name}: content");
        assert_eq!(e, embed, "{name}: embed");
        assert_eq!(k, components, "{name}: components");
    }
}

/// Each reveal variant's title, description, fields and colour, and the
/// prompt cards' colours -- the parts the JSON tests above do not reach.
#[test]
fn gp_cards_keep_their_titles_and_colours() {
    let res = GpTrackResult {
        wrong_prompt: false,
        round_idx: 0,
        total_rounds: 2,
        track_idx: 0,
        total_tracks: 2,
        prompt: "Cry song.".into(),
        submitter: A,
        title: "song".into(),
        url: "https://example.invalid/song".into(),
        correct: vec![],
        fooled_everyone: false,
        likes: 3,
        played_full: false,
        guessable: false,
        scores: vec![(A, 30)],
        message: None,
        text_channel: TC,
        next: GpNext::Finished(vec![]),
        failed: false,
        held: false,
        round: None,
    };
    let title = format!("{GP_ROUND_TITLE} 1/2 · {GP_SONG_TITLE} 1/2");
    let names = |c: &crack_model::Card| -> Vec<String> {
        c.fields.iter().map(|f| f.name.clone()).collect()
    };
    let check = |res: &GpTrackResult, colour: u32, tail: &str, fields: &[&str]| {
        let c = gp_reveal_embed(&GpRevealView::from(res));
        assert_eq!(c.title.as_deref(), Some(title.as_str()));
        let d = c.description.as_deref().unwrap();
        assert!(d.starts_with("*Cry song.*\n\n[**song**]"), "{d}");
        assert!(d.ends_with(tail), "{d}");
        assert_eq!(names(&c), fields);
        assert_eq!(c.colour, Some(colour));
    };
    let revealed = format!("{GP_REVEAL} <@100>");
    check(&res, 0x1F_8B_4C, &revealed, &[GP_LIKES, GP_SCOREBOARD]);
    let failed = GpTrackResult {
        failed: true,
        ..res.clone()
    };
    check(
        &failed,
        0xE7_4C_3C,
        &revealed,
        &[GP_TRACK_FAILED, GP_SCOREBOARD],
    );
    let held = GpTrackResult {
        held: true,
        ..res.clone()
    };
    check(&held, 0x54_6E_7A, GP_REVEAL_HELD, &[GP_LIKES]);
    let held_failed = GpTrackResult {
        held: true,
        failed: true,
        ..res
    };
    check(&held_failed, 0xE7_4C_3C, GP_REVEAL_HELD, &[GP_TRACK_FAILED]);

    let opened = GpWindowOpened {
        wrong_prompt: false,
        round_idx: 1,
        total_rounds: 3,
        prompt: "p".into(),
        category: None,
        closes_at: NOW,
        timer_secs: TIMER,
        generation: 4,
        text_channel: TC,
    };
    assert_eq!(
        gp_prompt_embed(&GpPromptView::from(&opened)).colour,
        Some(0x11_CA_80)
    );
    let closed = GpWindowClosed {
        wrong_prompt: false,
        round_idx: 1,
        total_rounds: 3,
        prompt: "p".into(),
        category: None,
        prompt_message: None,
        count: 4,
        dropped: Vec::new(),
        text_channel: TC,
        next: GpNext::Finished(vec![]),
    };
    assert_eq!(
        gp_prompt_closed_embed(&GpClosedView::from(&closed)).colour,
        Some(0x54_6E_7A)
    );

    assert_eq!(gp_scoreboard_embed(&[], "t").colour, Some(0xF1_C4_0F));
    assert_eq!(
        gp_round_results_embed(&GpRoundView::from(&round_result("t"))).colour,
        Some(0xC2_7C_0E)
    );
    assert_eq!(gp_rules_embed().colour, Some(0x11_CA_80));
    let submitting = GpStatus::Submitting {
        host: A,
        round: 1,
        total: 3,
        prompt: "p".into(),
        closes_at: NOW,
        submitted: vec![],
        scores: vec![],
    };
    assert_eq!(
        gp_status_embed(&GpStatusView::from(&submitting)).colour,
        Some(0x11_CA_80)
    );
    let playing = GpStatus::Playing {
        round: 1,
        total: 3,
        track: 1,
        tracks: 2,
        prompt: "p".into(),
        guessed: vec![],
        likes: 0,
        scores: vec![],
    };
    assert_eq!(
        gp_status_embed(&GpStatusView::from(&playing)).colour,
        Some(0x72_89_DA)
    );
}

/// Players as the refs a song view holds.
fn user_players(players: &[(UserId, String)]) -> Vec<(crack_model::UserRef, String)> {
    players
        .iter()
        .map(|(id, name)| (id.to_ref(), name.clone()))
        .collect()
}

fn wrong_prompt_game(data: &GpData) -> GpWindowOpened {
    wrong_prompt_game_with(data, &["one", "two", "three"], 1)
}

fn wrong_prompt_game_with(data: &GpData, pairs: &[&str], rounds: usize) -> GpWindowOpened {
    wrong_prompt_game_of(data, &[A, B, C, D], pairs, rounds)
}

/// As [`wrong_prompt_game_with`], with exactly `joined` opted in.
fn wrong_prompt_game_of(
    data: &GpData,
    joined: &[UserId],
    pairs: &[&str],
    rounds: usize,
) -> GpWindowOpened {
    use crate::gp_prompts::WrongPromptPair;

    let deck = pairs
        .iter()
        .map(|name| WrongPromptPair {
            majority: format!("{name} majority"),
            alternate: format!("{name} alternate"),
        })
        .collect();
    data.gp_start_wrong_prompt(
        G,
        A,
        "alice".into(),
        VC,
        TC,
        joined.to_vec(),
        deck,
        rounds,
        90,
        None,
        NOW,
    )
    .unwrap()
}

fn submit_wrong_prompt(data: &GpData, opened: &GpWindowOpened) -> GpTrackStart {
    let members = [A, B, C, D];
    for (idx, player) in members.into_iter().enumerate() {
        let generation = data.gp_submission_generation(G, player).unwrap();
        assert_eq!(generation, Some(opened.generation));
        let submission = data
            .gp_submit_if(
                G,
                player,
                player.to_string(),
                track(&player.to_string()),
                &members,
                generation,
            )
            .unwrap();
        assert_eq!(submission.everyone_in, idx == members.len() - 1);
    }
    let closed = data.gp_close_window(G, A, &mut rng(), NOW + 1).unwrap();
    let GpNext::Track(track) = closed.next else {
        panic!("four submitted songs should play");
    };
    *track
}

fn play_wrong_prompt_attempt(data: &GpData, mut start: GpTrackStart, first: GpPlayed) -> GpNext {
    for clip in 0..4 {
        let result = data
            .gp_finish_track_if(
                G,
                start.generation,
                start.round_idx,
                start.track_idx,
                NOW + 10 + clip,
                if clip == 0 { first } else { GpPlayed::Heard },
            )
            .unwrap();
        assert!(
            result.round.is_none(),
            "ballot result must stay hidden before voting"
        );
        assert!(result.scores.iter().all(|(_, score)| *score == 0));
        if let GpNext::Track(next) = result.next {
            start = *next;
        } else {
            return result.next;
        }
    }
    panic!("the round should leave playback");
}

#[test]
fn wrong_prompt_private_cards_and_round_scoring() {
    for caught in [false, true] {
        let data = data();
        let opened = wrong_prompt_game(&data);
        let members = [A, B, C, D];
        assert!(opened.wrong_prompt);
        data.gp_prepare_wrong_prompt(G, opened.generation, members.to_vec(), &mut rng(), NOW)
            .unwrap();
        let spectator = UserId::new(500);
        assert!(data
            .gp_wrong_prompt_card(G, opened.generation, spectator)
            .is_err());
        assert!(data.gp_submission_generation(G, spectator).is_err());
        let odd = members
            .into_iter()
            .filter(|player| {
                data.gp_wrong_prompt_card(G, opened.generation, *player)
                    .unwrap()
                    .ends_with("alternate")
            })
            .collect::<Vec<_>>();
        assert_eq!(odd.len(), 1);
        let odd = odd[0];
        let start = submit_wrong_prompt(&data, &opened);
        assert!(start.wrong_prompt && start.players.is_empty());
        let GpNext::Discuss(discussion) = play_wrong_prompt_attempt(&data, start, GpPlayed::Heard)
        else {
            panic!("all four clips played");
        };
        assert_eq!(
            discussion.closes_at,
            NOW + 13 + GP_WRONG_PROMPT_DISCUSSION_SECS
        );
        let ballot = data
            .gp_open_wrong_prompt_ballot(G, discussion.generation, discussion.closes_at)
            .unwrap();
        assert_eq!(
            ballot.closes_at,
            discussion.closes_at + GP_WRONG_PROMPT_BALLOT_SECS
        );

        let tracks = game(&data).rounds[0]
            .tracks
            .iter()
            .map(|t| t.submitter)
            .collect::<Vec<_>>();
        let odd_clip = tracks.iter().position(|t| *t == odd).unwrap();
        let regular = tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| **t != odd)
            .collect::<Vec<_>>();
        let vote_time = ballot.closes_at - 1;
        assert!(data
            .gp_wrong_prompt_vote(G, ballot.generation, odd, odd_clip, vote_time)
            .is_err());
        assert!(!data
            .gp_wrong_prompt_choices(G, ballot.generation, odd, vote_time)
            .unwrap()
            .contains(&odd_clip));
        assert!(data
            .gp_wrong_prompt_choices(G, ballot.generation, spectator, vote_time)
            .is_err());
        assert!(data
            .gp_wrong_prompt_choices(G, ballot.generation, odd, ballot.closes_at)
            .is_err());
        assert!(!data
            .gp_wrong_prompt_vote(G, ballot.generation, *regular[0].1, odd_clip, vote_time)
            .unwrap());
        assert!(data
            .gp_wrong_prompt_vote(G, ballot.generation, *regular[0].1, odd_clip, vote_time)
            .is_err());
        assert!(!data
            .gp_wrong_prompt_vote(G, ballot.generation, *regular[1].1, odd_clip, vote_time)
            .unwrap());
        let target = if caught { odd_clip } else { regular[0].0 };
        assert!(!data
            .gp_wrong_prompt_vote(G, ballot.generation, *regular[2].1, target, vote_time)
            .unwrap());
        assert!(data
            .gp_wrong_prompt_vote(G, ballot.generation, odd, regular[0].0, vote_time)
            .unwrap());

        let finished = data
            .gp_finish_wrong_prompt_ballot(G, ballot.generation, vote_time)
            .unwrap();
        assert!(matches!(finished.next, GpNext::Finished(_)));
        let result = finished.result.unwrap();
        let detail = result.wrong_prompt.unwrap();
        assert_eq!(detail.odd_player, odd);
        assert_eq!(detail.odd_clip, odd_clip);
        assert_eq!(detail.caught, caught);
        assert_eq!(detail.votes[odd_clip], if caught { 3 } else { 2 });
        assert_eq!(result.points.len(), 3);
        assert_eq!(
            result.scores.iter().find(|(p, _)| *p == odd).unwrap().1,
            if caught { 0 } else { 2 }
        );
        assert!(data
            .gp_finish_wrong_prompt_ballot(G, ballot.generation, vote_time)
            .is_none());
    }
}

#[test]
fn wrong_prompt_unheard_and_empty_ballots_retry_with_fresh_pairs() {
    let data = data();
    let first = wrong_prompt_game(&data);
    let members = vec![A, B, C, D];
    data.gp_prepare_wrong_prompt(G, first.generation, members.clone(), &mut rng(), NOW)
        .unwrap();
    let card = data.gp_wrong_prompt_card(G, first.generation, A).unwrap();
    let first_track = submit_wrong_prompt(&data, &first);
    let expired_track = first_track.generation;
    let GpNext::Retry { next, .. } =
        play_wrong_prompt_attempt(&data, first_track, GpPlayed::CutShort)
    else {
        panic!("fewer than four songs heard should retry");
    };
    let GpNext::Window(second) = *next else {
        panic!("expected a new submission window");
    };
    assert_eq!(second.round_idx, first.round_idx);
    data.gp_prepare_wrong_prompt(G, second.generation, members.clone(), &mut rng(), NOW)
        .unwrap();
    let second_card = data.gp_wrong_prompt_card(G, second.generation, A).unwrap();
    assert_ne!(card, second_card);
    assert!(data.gp_wrong_prompt_card(G, first.generation, A).is_err());

    let second_track = submit_wrong_prompt(&data, &second);
    assert!(data
        .gp_finish_track_if(G, expired_track, 0, 0, NOW, GpPlayed::Heard)
        .is_none());
    let GpNext::Discuss(discussion) =
        play_wrong_prompt_attempt(&data, second_track, GpPlayed::Heard)
    else {
        panic!("the second attempt's four clips played");
    };
    let ballot = data
        .gp_open_wrong_prompt_ballot(G, discussion.generation, discussion.closes_at)
        .unwrap();
    let finished = data
        .gp_finish_wrong_prompt_ballot(G, ballot.generation, ballot.closes_at)
        .unwrap();
    assert!(finished.result.is_none());
    let GpNext::Retry { next, .. } = finished.next else {
        panic!("an empty ballot should retry");
    };
    let GpNext::Window(third) = *next else {
        panic!("expected a fresh attempt after the empty ballot");
    };
    assert_eq!(third.round_idx, first.round_idx);
    data.gp_prepare_wrong_prompt(G, third.generation, members, &mut rng(), NOW)
        .unwrap();
    let third_card = data.gp_wrong_prompt_card(G, third.generation, A).unwrap();
    assert_ne!(card, third_card);
    assert_ne!(second_card, third_card);
}

#[test]
fn wrong_prompt_ends_when_a_retry_used_the_last_pair() {
    let data = data();
    let members = vec![A, B, C, D];
    let first = wrong_prompt_game_with(&data, &["one", "two"], 2);
    data.gp_prepare_wrong_prompt(G, first.generation, members.clone(), &mut rng(), NOW)
        .unwrap();
    let track = submit_wrong_prompt(&data, &first);
    let GpNext::Retry { next, .. } = play_wrong_prompt_attempt(&data, track, GpPlayed::CutShort)
    else {
        panic!("fewer than four songs heard should retry");
    };
    let GpNext::Window(second) = *next else {
        panic!("the second pair is still in the deck");
    };
    data.gp_prepare_wrong_prompt(G, second.generation, members.clone(), &mut rng(), NOW)
        .unwrap();
    let odd_player = members
        .iter()
        .copied()
        .find(|&player| {
            data.gp_wrong_prompt_card(G, second.generation, player)
                .unwrap()
                .ends_with("alternate")
        })
        .unwrap();
    let track = submit_wrong_prompt(&data, &second);
    let GpNext::Discuss(discussion) = play_wrong_prompt_attempt(&data, track, GpPlayed::Heard)
    else {
        panic!("all four clips played");
    };
    let ballot = data
        .gp_open_wrong_prompt_ballot(G, discussion.generation, discussion.closes_at)
        .unwrap();
    let odd = game(&data).rounds[0]
        .tracks
        .iter()
        .position(|t| t.submitter == odd_player)
        .unwrap();
    let voter = game(&data).rounds[0].tracks[(odd + 1) % 4].submitter;
    data.gp_wrong_prompt_vote(G, ballot.generation, voter, odd, ballot.closes_at - 1)
        .unwrap();
    let finished = data
        .gp_finish_wrong_prompt_ballot(G, ballot.generation, ballot.closes_at)
        .unwrap();
    assert!(finished.result.is_some(), "the round counted");
    let GpNext::Retry {
        round_idx,
        reason,
        next,
        ..
    } = finished.next
    else {
        panic!("round two has no pair left");
    };
    assert_eq!(round_idx, 1);
    assert_eq!(reason, "All prompt pairs have been used.");
    assert!(matches!(*next, GpNext::Finished(_)));
}

#[test]
fn wrong_prompt_retries_when_the_alternate_player_sends_nothing() {
    let data = data();
    let e = UserId::new(600);
    let members = vec![A, B, C, D, e];
    let opened = wrong_prompt_game_of(&data, &members, &["one", "two", "three"], 1);
    data.gp_prepare_wrong_prompt(G, opened.generation, members.clone(), &mut rng(), NOW)
        .unwrap();
    let odd = members
        .iter()
        .copied()
        .find(|&player| {
            data.gp_wrong_prompt_card(G, opened.generation, player)
                .unwrap()
                .ends_with("alternate")
        })
        .unwrap();
    for player in members.iter().copied().filter(|&player| player != odd) {
        let generation = data.gp_submission_generation(G, player).unwrap();
        let outcome = data
            .gp_submit_if(
                G,
                player,
                player.to_string(),
                track(&player.to_string()),
                &members,
                generation,
            )
            .unwrap();
        assert_eq!(outcome.of, members.len(), "the dealt roster is counted");
    }
    let closed = data.gp_close_window(G, A, &mut rng(), NOW + 1).unwrap();
    let GpNext::Retry { reason, next, .. } = closed.next else {
        panic!("a round without the alternate prompt cannot be played");
    };
    assert_eq!(reason, "The alternate prompt had no submission.");
    assert!(matches!(*next, GpNext::Window(_)), "a fresh pair is dealt");
}

#[test]
fn save_is_a_snapshot_without_votes_or_membership_changes() {
    let data = data();
    assert_eq!(
        data.gp_save_track(G, 0, 0).unwrap_err(),
        CrackedError::NoGameInProgress
    );
    game_with(&data, &["p1"]);
    submit(&data, A, "alice", "a");
    assert_eq!(
        data.gp_save_track(G, 0, 0).unwrap_err(),
        CrackedError::GameNotPlaying
    );
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    let before = game(&data);
    assert!(data.gp_save_track(G, 0, 0).is_ok());
    assert!(data.gp_save_track(G, 0, 0).is_ok());
    let after = game(&data);
    assert_eq!(before.players, after.players);
    assert_eq!(before.sorted_scores(), after.sorted_scores());
    assert!(after.rounds[0].tracks[0].likes.is_empty());
    assert!(after.rounds[0].tracks[0].guesses.is_empty());
    assert_eq!(
        data.gp_save_track(G, 0, 1).unwrap_err(),
        CrackedError::StaleRound
    );
    assert_eq!(
        parse_custom_id(&gp_custom_id(GpComponent::Save, G, 3, 4)),
        Some((GpComponent::Save, G, 3, 4))
    );
    let buttons =
        serde_json::to_value(rows_of(gp_components(&G.to_ref(), 0, 0, &[], false))).unwrap();
    assert_eq!(buttons[0]["components"][1]["custom_id"], "gp:s:1:0:0");
}

const E: UserId = UserId::new(500);
const F: UserId = UserId::new(600);

fn deal(data: &GpData, opened: &GpWindowOpened, present: &[UserId]) -> Result<i64, CrackedError> {
    data.gp_prepare_wrong_prompt(G, opened.generation, present.to_vec(), &mut rng(), NOW)
}

/// Send a song from each of `players` and close the window.
fn send_and_close(data: &GpData, players: &[UserId]) -> GpWindowClosed {
    for &player in players {
        let generation = data.gp_submission_generation(G, player).unwrap();
        data.gp_submit_if(
            G,
            player,
            player.to_string(),
            track(&player.to_string()),
            &[],
            generation,
        )
        .unwrap();
    }
    data.gp_close_window(G, A, &mut rng(), NOW + 1).unwrap()
}

fn joined(data: &GpData) -> Vec<UserId> {
    let mut joined = game(data).wrong_prompt.unwrap().joined;
    joined.sort_unstable();
    joined
}

fn retried(closed: GpWindowClosed) -> GpWindowOpened {
    let GpNext::Retry { next, .. } = closed.next else {
        panic!("too few songs should retry");
    };
    let GpNext::Window(opened) = *next else {
        panic!("expected a fresh window");
    };
    opened
}

/// Being in the voice channel is not enough: only joined players are dealt to
/// or waited for.
#[test]
fn wrong_prompt_deals_only_to_those_who_joined() {
    let data = data();
    let opened = wrong_prompt_game(&data);
    deal(&data, &opened, &[A, B, C, D, E, F]).unwrap();
    assert!(data.gp_wrong_prompt_card(G, opened.generation, D).is_ok());
    let err = data
        .gp_wrong_prompt_card(G, opened.generation, E)
        .unwrap_err();
    assert!(err.to_string().contains("/aa join"), "{err}");
    assert!(data.gp_submission_generation(G, E).is_err());
    // `submit_wrong_prompt` checks that the fourth song completes the room.
    submit_wrong_prompt(&data, &opened);
}

#[test]
fn wrong_prompt_needs_four_joined_players_in_voice() {
    let data = data();
    let opened = wrong_prompt_game(&data);
    assert!(deal(&data, &opened, &[A, B, C, E, F]).is_err());
}

#[test]
fn a_late_join_plays_from_the_next_round() {
    let data = data();
    let opened = wrong_prompt_game_with(&data, &["one", "two", "three"], 2);
    deal(&data, &opened, &[A, B, C, D, E]).unwrap();
    assert_eq!(data.gp_join(G, E).unwrap(), GpJoinOutcome::NextRound);
    assert_eq!(data.gp_join(G, E).unwrap(), GpJoinOutcome::AlreadyIn);
    let err = data
        .gp_wrong_prompt_card(G, opened.generation, E)
        .unwrap_err();
    assert!(err.to_string().contains("next round"), "{err}");
    let closed = send_and_close(&data, &[A, B, C, D]);
    assert!(closed.dropped.is_empty(), "erin was never dealt in");
    assert_eq!(joined(&data), [A, B, C, D, E]);

    let GpNext::Track(start) = closed.next else {
        panic!("four songs should play");
    };
    let GpNext::Retry { next, .. } = play_wrong_prompt_attempt(&data, *start, GpPlayed::CutShort)
    else {
        panic!("a retry");
    };
    let GpNext::Window(opened) = *next else {
        panic!("a window");
    };
    deal(&data, &opened, &[A, B, C, D, E]).unwrap();
    assert!(data.gp_wrong_prompt_card(G, opened.generation, E).is_ok());
}

#[test]
fn sending_no_song_drops_a_player_until_they_join_again() {
    let data = data();
    let all = [A, B, C, D, E, F];
    let opened = wrong_prompt_game_of(&data, &all, &["one", "two", "three", "four"], 3);
    deal(&data, &opened, &all).unwrap();
    let closed = send_and_close(&data, &[A, B, C, D]);
    assert_eq!(closed.dropped, [E, F]);
    let text = gp_dropped_text(&closed).unwrap();
    assert!(text.contains("<@500>, <@600>") && text.contains("/aa join"));
    assert_eq!(joined(&data), [A, B, C, D]);
    assert_eq!(data.gp_join(G, F).unwrap(), GpJoinOutcome::NextRound);
    assert_eq!(joined(&data), [A, B, C, D, F]);
}

/// Dropping someone from a four-player game would end it, so the first time
/// they are let off and the round is replayed. The second time ends the game.
#[test]
fn a_four_player_game_survives_one_missed_window_but_not_two() {
    let data = data();
    let opened = wrong_prompt_game_with(&data, &["one", "two", "three", "four"], 2);
    deal(&data, &opened, &[A, B, C, D]).unwrap();
    let closed = send_and_close(&data, &[A, B, C]);
    assert!(closed.dropped.is_empty());
    let opened = retried(closed);
    assert_eq!(joined(&data), [A, B, C, D]);
    deal(&data, &opened, &[A, B, C, D]).unwrap();
    let closed = send_and_close(&data, &[A, B, C]);
    assert!(closed.dropped.is_empty(), "nothing to come back for");
    let GpNext::Retry { next, .. } = closed.next else {
        panic!("three songs cannot be played");
    };
    assert!(matches!(*next, GpNext::Finished(_)));
}

/// Someone who joined and then left the voice channel is not one of the players
/// left, so the four who are there still get their replay.
#[test]
fn a_joined_player_out_of_voice_does_not_cost_the_others_their_replay() {
    let data = data();
    let opened = wrong_prompt_game_of(&data, &[A, B, C, D, E], &["one", "two", "three"], 2);
    deal(&data, &opened, &[A, B, C, D]).unwrap();
    let closed = send_and_close(&data, &[A, B, C]);
    assert!(closed.dropped.is_empty(), "dave is let off");
    let opened = retried(closed);
    assert_eq!(joined(&data), [A, B, C, D, E]);
    deal(&data, &opened, &[A, B, C, D]).expect("the same four play the replay");
}

/// The let-off is only mentioned when there is a replay to use it in: with no
/// spare prompts the game ends here.
#[test]
fn a_replay_is_promised_only_when_there_is_one() {
    for (pairs, promised) in [(&["one", "two"][..], true), (&["one"][..], false)] {
        let data = data();
        let opened = wrong_prompt_game_with(&data, pairs, 1);
        deal(&data, &opened, &[A, B, C, D]).unwrap();
        let GpNext::Retry { reason, next, .. } = send_and_close(&data, &[A, B, C]).next else {
            panic!("three songs cannot be played");
        };
        assert_eq!(matches!(*next, GpNext::Window(_)), promised);
        assert_eq!(reason.contains("Nobody is out"), promised, "{reason}");
    }
}

#[test]
fn a_full_window_earns_the_let_off_back() {
    let data = data();
    let opened = wrong_prompt_game_with(&data, &["one", "two", "three", "four"], 2);
    deal(&data, &opened, &[A, B, C, D]).unwrap();
    let opened = retried(send_and_close(&data, &[A, B, C]));
    assert!(game(&data).wrong_prompt.unwrap().let_off);
    deal(&data, &opened, &[A, B, C, D]).unwrap();
    send_and_close(&data, &[A, B, C, D]);
    assert!(!game(&data).wrong_prompt.unwrap().let_off);
}

#[test]
fn classic_stops_waiting_for_whoever_sent_nothing() {
    let data = data();
    let vc = [A, B, C, D];
    let send = |user: UserId| {
        data.gp_submit(G, user, user.to_string(), track("song"), &vc)
            .unwrap()
    };
    let close = || data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    game_with(&data, &["one", "two", "three", "four"]);
    for user in [A, B, C] {
        assert!(!send(user).everyone_in, "round one waits for dave too");
    }
    // Dave never played, so there is nothing to announce.
    assert!(close().dropped.is_empty());
    play_out(&data, 0);

    // Round two waits for the three who played, and carol misses it.
    assert!(!send(A).everyone_in);
    let out = send(B);
    assert_eq!((out.everyone_in, out.of), (false, 3));
    let closed = close();
    assert_eq!(closed.dropped, [C]);
    assert!(gp_dropped_text(&closed).unwrap().contains("/aa submit"));
    play_out(&data, 1);

    // Round three: dave asks in, so it waits for him; carol just sends.
    assert_eq!(data.gp_join(G, D).unwrap(), GpJoinOutcome::ThisRound);
    send(C);
    send(A);
    let out = send(B);
    assert_eq!((out.everyone_in, out.of), (false, 4));
    assert!(send(D).everyone_in);
    assert!(close().dropped.is_empty());
    play_out(&data, 2);

    // The last round has no later one to come back for.
    send(A);
    send(B);
    assert!(close().dropped.is_empty());
    assert!(data.gp_join(G, C).is_err(), "no next round to join");
}

/// One song says nothing about who is still playing, and a window that waited
/// for a single player would close on a round nobody can guess.
#[test]
fn a_one_song_classic_round_drops_nobody() {
    let data = data();
    game_with(&data, &["one", "two", "three"]);
    submit(&data, A, "alice", "a");
    submit(&data, B, "bob", "b");
    data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    play_out(&data, 0);
    submit(&data, A, "alice", "a");
    let closed = data.gp_close_window(G, A, &mut rng(), NOW).unwrap();
    assert!(closed.dropped.is_empty());
    play_out(&data, 1);
    // Alice and bob have left voice; carol's song alone must not close it.
    let out = data
        .gp_submit(G, C, "carol".into(), track("c"), &[C, D])
        .unwrap();
    assert!(!out.everyone_in);
}
