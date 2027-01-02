use super::state::Vote;
use super::*;
use crate::messaging::test_support::{FakePress, PressOp};
use crate::{music::PlaybackOwner, DataInner};
use crack_music::music::{
    ops::test_support::{test_music_data_in, titled},
    play_order::PlayMode,
    view::{Requester, Standing},
};
use crack_types::QueryType;
use serenity::all::ModalInteractionData;

const G: GuildId = GuildId::new(1);
const TEXT: GenericChannelId = GenericChannelId::new(20);
const VOICE: ChannelId = ChannelId::new(10);
const ANN: UserId = UserId::new(100);
const BOB: UserId = UserId::new(101);
const CAT: UserId = UserId::new(102);

fn song(title: &str) -> Song {
    Song {
        label: TrackLabel {
            title: Some(title.into()),
            url: Some(format!("https://example.com/{title}")),
            duration: None,
        },
        thumbnail: None,
    }
}

/// A chain Ann opened and Bob connected to.
fn running() -> Data {
    let data = Data::default();
    let mut chain = Chain::new(7, TEXT, None, vec![ANN, BOB], 120, 0);
    // Both ran out of time, so either may go.
    for _ in 0..2 {
        chain.advance(&[ANN, BOB], Passed::Missed, 0);
    }
    chain.push(song("one"), ANN, None, IDEAS[0]);
    chain.push(song("two"), BOB, Some("both are numbers"), IDEAS[0]);
    data.connections_games.insert(G, chain);
    data
}

fn who(user: UserId, voice: Option<ChannelId>) -> Presser<'static> {
    Presser {
        guild: Some(G),
        user,
        is_bot: false,
        member: None,
        channel: TEXT,
        voice,
        listeners: vec![ANN, BOB, CAT],
    }
}

async fn pressed(data: &Data, id: &str, who: Presser<'_>) -> Vec<PressOp> {
    let press = FakePress::default();
    answer_button(data, &press, id, who, Some(VOICE))
        .await
        .unwrap();
    press.ops()
}

/// The one private answer in `ops`.
fn refusal(ops: &[PressOp]) -> &str {
    match ops {
        [PressOp::Respond {
            ephemeral: true,
            text,
        }] => text,
        other => panic!("expected one private answer, got {other:?}"),
    }
}

#[test]
fn connections_is_registered_and_every_subcommand_runs_the_music_check() {
    let command = crate::commands::commands_to_register()
        .into_iter()
        .find(|command| command.name == "connections")
        .expect("registered");
    assert!(command.guild_only);
    let names: Vec<_> = command
        .subcommands
        .iter()
        .map(|sub| sub.name.as_ref())
        .collect();
    assert_eq!(
        names,
        ["start", "add", "show", "join", "leave", "kick", "end"]
    );
    for sub in &command.subcommands {
        assert_eq!(sub.checks.len(), 1, "{}", sub.name);
    }
}

#[test]
fn only_a_moderator_can_kick() {
    use serenity::all::Permissions;
    for sub in connections().subcommands {
        let needs = sub.required_permissions.contains(Permissions::MANAGE_GUILD);
        assert_eq!(needs, sub.name == "kick", "{}", sub.name);
    }
}

/// Ann is up, then Bob.
fn taking_turns() -> Data {
    let data = Data::default();
    data.connections_games
        .insert(G, Chain::new(7, TEXT, None, vec![ANN, BOB], 120, 0));
    data
}

#[tokio::test]
async fn add_is_refused_out_of_turn() {
    let data = taking_turns();
    let ops = pressed(&data, "connections:7:add", who(BOB, Some(VOICE))).await;
    assert!(refusal(&ops).contains("<@100>’s turn"), "{ops:?}");
    let ops = pressed(&data, "connections:7:add", who(ANN, Some(VOICE))).await;
    assert!(matches!(&ops[..], [PressOp::Modal(_)]), "{ops:?}");
}

#[test]
fn a_timer_passes_on_only_the_turn_it_was_started_for() {
    let data = taking_turns();
    let current = || data.connections_games.get(&G).and_then(|c| Timed::of(&c));
    let first = current().unwrap();
    let expired = first.expire(&data, G, &[ANN, BOB]).unwrap();
    assert_eq!(expired.channel, TEXT);
    assert!(expired.message.content.unwrap().contains("<@101>"));
    assert_eq!(expired.next, current());
    assert!(first.expire(&data, G, &[ANN, BOB]).is_none(), "stale");
    // Bob is as slow: now anyone may go, and nothing is timed.
    let expired = current().unwrap().expire(&data, G, &[ANN, BOB]).unwrap();
    assert_eq!(expired.next, None);
    assert_eq!(current(), None);
}

#[tokio::test]
async fn the_clock_waits_for_a_lookup_but_not_forever() {
    tokio::time::pause();
    let data = taking_turns();
    let timed = data
        .connections_games
        .get(&G)
        .and_then(|c| Timed::of(&c))
        .unwrap();
    for (looking_up, secs) in [(false, 120), (true, 120 + LOOKUP_GRACE_SECS)] {
        hold_clock(&data, G, ANN, looking_up);
        let started = tokio::time::Instant::now();
        timed.wait(&data, G).await;
        assert_eq!(started.elapsed().as_secs(), secs);
    }
}

#[tokio::test]
async fn only_someone_who_joined_may_add() {
    let data = running();
    let ops = pressed(&data, "connections:7:add", who(CAT, Some(VOICE))).await;
    assert!(refusal(&ops).contains("/connections join"), "{ops:?}");
    let ops = pressed(&data, "connections:7:join", who(CAT, Some(VOICE))).await;
    assert_eq!(refusal(&ops), JOINED);
    let ops = pressed(&data, "connections:7:add", who(CAT, Some(VOICE))).await;
    assert!(matches!(&ops[..], [PressOp::Modal(_)]), "{ops:?}");
}

#[tokio::test]
async fn a_turn_opens_when_the_last_song_starts() {
    tokio::time::pause();
    let data = playing(PlayMode::Linear);
    let turn = || data.connections_games.get(&G).and_then(|c| Timed::of(&c));
    // The first song plays at once, so Bob may go at once.
    chained(&data, ANN, "one").await.unwrap();
    assert_eq!(turn().unwrap().cued(&data, G).await, Some(None));
    // The second has to wait for it, and so does Ann.
    chained(&data, BOB, "two").await.unwrap();
    let anns = turn().unwrap();
    let hour = Duration::from_secs(3600);
    let waited = tokio::time::timeout(hour, anns.cued(&data, G)).await;
    assert!(waited.is_err(), "not while the first song plays");
    let early = chained(&data, ANN, "three").await.unwrap_err();
    assert!(
        matches!(&early, Refusal::Rule(text) if text.contains("starts playing")),
        "{early:?}"
    );
    assert_eq!(data.queue(G).len(), 2);

    let guard = data
        .lock_queue(G, PlaybackOwner::Free, Actor::button(ANN, ADD_COMMAND))
        .await
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "stands in for the first song ending"
    )]
    crack_music::music::queue::remove_at(&guard, 0).await;
    drop(guard);
    let (channel, message) = anns.cued(&data, G).await.unwrap().unwrap();
    assert_eq!(channel, TEXT);
    let text = message.content.unwrap();
    assert!(text.contains("<@100>, you’re up"), "{text}");
    assert_eq!(anns.cued(&data, G).await, Some(None), "said once");
    // A turn that ended leaves nothing to wait for.
    chained(&data, ANN, "three").await.unwrap();
    assert_eq!(anns.cued(&data, G).await, None);
}

/// Both queue songs, or read the queue to start from, so a game refuses them.
/// Looking at a chain or ending it does neither.
#[test]
fn a_game_blocks_only_what_touches_the_queue() {
    use crate::commands::music::gp::GP_BLOCKED_COMMANDS;
    assert!(GP_BLOCKED_COMMANDS.contains(&"connections start"));
    assert!(GP_BLOCKED_COMMANDS.contains(&ADD_COMMAND));
    assert!(!GP_BLOCKED_COMMANDS.contains(&"connections show"));
    assert!(!GP_BLOCKED_COMMANDS.contains(&"connections end"));
}

#[tokio::test]
async fn add_opens_a_modal_for_the_end_of_the_chain() {
    let data = running();
    let id = GamePress::Add.id(7);
    assert_eq!(
        pressed(&data, &id, who(ANN, Some(VOICE))).await,
        [PressOp::Modal("connections:7:after:2".into())]
    );
    // The same button on an old card still means the newest song.
    data.connections_games
        .get_mut(&G)
        .unwrap()
        .push(song("three"), ANN, Some("why"), IDEAS[0]);
    assert_eq!(
        pressed(&data, &id, who(BOB, Some(VOICE))).await,
        [PressOp::Modal("connections:7:after:3".into())]
    );
}

#[tokio::test]
async fn a_vote_redraws_the_card_and_your_own_link_is_refused() {
    let data = running();
    let id = GamePress::Vote(2, Vote::Solid).id(7);
    let ops = pressed(&data, &id, who(ANN, Some(VOICE))).await;
    assert!(
        matches!(&ops[..], [PressOp::Update { rows: 1, .. }]),
        "{ops:?}"
    );
    let ops = pressed(&data, &id, who(BOB, Some(VOICE))).await;
    assert!(refusal(&ops).contains("your own link"), "{ops:?}");
}

#[tokio::test]
async fn a_press_from_outside_the_voice_channel_is_refused() {
    let data = running();
    for id in [GamePress::Add.id(7), GamePress::Vote(2, Vote::Solid).id(7)] {
        for voice in [None, Some(ChannelId::new(11))] {
            let ops = pressed(&data, &id, who(ANN, voice)).await;
            assert!(!refusal(&ops).contains("ended"), "{ops:?}");
        }
    }
}

#[tokio::test]
async fn a_press_on_a_finished_chain_says_so() {
    let data = running();
    let ops = pressed(&data, "connections:6:add", who(ANN, Some(VOICE))).await;
    assert_eq!(refusal(&ops), GAME_ENDED);
    data.connections_games.remove(&G);
    let ops = pressed(&data, "connections:7:add", who(ANN, None)).await;
    assert_eq!(refusal(&ops), GAME_ENDED);
}

#[tokio::test]
async fn a_game_refuses_the_buttons_in_its_own_words() {
    let data = running();
    data.claim_playback(G, PlaybackOwner::FinishLyrics).unwrap();
    let ops = pressed(&data, "connections:7:add", who(ANN, Some(VOICE))).await;
    let press = FakePress::default();
    press
        .respond(
            Refusal::Failed(CrackedError::GameInProgress).rendered(),
            true,
        )
        .await
        .unwrap();
    assert_eq!(ops, press.ops());
}

#[test]
fn the_modal_asks_for_a_connection_only_when_there_is_a_song_to_connect_to() {
    let json = |chain: &Chain| serde_json::to_value(add_modal(chain)).unwrap();
    let mut chain = Chain::new(7, TEXT, None, Vec::new(), 120, 0);
    let modal = json(&chain);
    assert_eq!(modal["components"].as_array().unwrap().len(), 1);
    let long = "x".repeat(200);
    chain.push(song(&long), ANN, None, IDEAS[0]);
    let modal = json(&chain);
    let fields = modal["components"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[1]["component"]["custom_id"], CONNECTION_FIELD);
    assert_eq!(fields[1]["component"]["required"], true);
    // Discord refuses a modal over its limits.
    let length = |value: &serde_json::Value| value.as_str().unwrap().chars().count();
    assert!(length(&modal["title"]) <= MODAL_TITLE_MAX);
    assert!(length(&fields[1]["description"]) <= MODAL_DESC_MAX);
}

#[test]
fn the_modal_reads_back_by_field() {
    let data: ModalInteractionData = serde_json::from_str(
        r#"{"custom_id": "connections:7:after:1", "components": [
            {"type": 18, "id": 1, "component":
                {"type": 4, "id": 2, "custom_id": "song", "value": "a song"}},
            {"type": 18, "id": 3, "component":
                {"type": 4, "id": 4, "custom_id": "connection", "value": "a reason"}}]}"#,
    )
    .unwrap();
    assert_eq!(
        typed(&data.components, SONG_FIELD).as_deref(),
        Some("a song")
    );
    assert_eq!(
        typed(&data.components, CONNECTION_FIELD).as_deref(),
        Some("a reason")
    );
    assert_eq!(typed(&data.components, "other"), None);
}

/// [`taking_turns`], with the bot in voice and queues that are kept.
fn playing(mode: PlayMode) -> Data {
    let music = test_music_data_in(VOICE);
    let data = Data(Arc::new(DataInner {
        voices: music.voices,
        queues: music.queues,
        slots: music.slots,
        play_mode_default: mode,
        ..DataInner::default()
    }));
    let chain = Chain::new(7, TEXT, None, vec![ANN, BOB], 120, 0);
    data.connections_games.insert(G, chain);
    data
}

fn found(name: &str) -> ResolvedTrack<'static> {
    let url = format!("https://example.com/{name}");
    let mut meta = titled(name);
    meta.source_url = Some(url.clone());
    ResolvedTrack::new(QueryType::VideoLink(url)).with_metadata(meta)
}

async fn chained(data: &Data, user: UserId, name: &str) -> Result<Chained, Refusal> {
    let at = data.connections_games.get(&G).unwrap().position();
    let who = Adder {
        guild: G,
        user,
        channel: TEXT,
        actor: Actor::button(user, ADD_COMMAND),
    };
    let song = found(name).with_user_id(user);
    chain_song(data, &who, at, Some("because"), &song, |voice| {
        require_same_voice(voice, Some(VOICE))?;
        Ok(vec![ANN, BOB])
    })
    .await
}

#[tokio::test]
async fn a_chained_song_is_its_adders_own_and_plays_in_the_servers_mode() {
    let data = playing(PlayMode::RoundRobin);
    let first = chained(&data, ANN, "one").await.unwrap();
    assert_eq!(first.link.unwrap().0, 1);
    assert!(first.started);
    let second = chained(&data, BOB, "two").await.unwrap();
    assert_eq!(second.link.unwrap().0, 2);
    assert!(!second.started);

    let queue = data.queue(G);
    assert_eq!(queue.mode(), PlayMode::RoundRobin);
    let owners: Vec<_> = queue
        .entries()
        .iter()
        .map(|e| (e.requester, e.standing))
        .collect();
    assert_eq!(
        owners,
        [ANN, BOB].map(|user| (Some(Requester::User(user)), Standing::Own))
    );
    // Theirs to take along: each one's queue is active here.
    for user in [ANN, BOB] {
        let elsewhere = GuildId::new(2);
        assert_eq!(
            door::active_elsewhere(&data.music_data(), user, elsewhere),
            Some(G)
        );
    }
}

#[tokio::test]
async fn a_song_the_chain_refuses_is_not_queued() {
    let data = playing(PlayMode::Linear);
    chained(&data, ANN, "one").await.unwrap();
    let again = chained(&data, BOB, "one").await.unwrap_err();
    assert!(
        matches!(&again, Refusal::Rule(text) if text.contains("already in this game")),
        "{again:?}"
    );
    assert_eq!(data.queue(G).len(), 1);
    assert_eq!(data.connections_games.get(&G).unwrap().position().len, 1);
}

#[tokio::test]
async fn a_queue_in_another_server_comes_along_and_is_told_of() {
    let there = GuildId::new(2);
    let data = playing(PlayMode::Linear);
    let music = data.music_data();
    let old = build_track(&found("old").with_user_id(ANN), &data.http_client).unwrap();
    let by = Actor::button(ANN, ADD_COMMAND);
    door::adding(&music, ANN, there, by, async |guard, turn| {
        enqueue_track_back(guard, turn, old).await;
        Ok(())
    })
    .await
    .unwrap();

    let added = chained(&data, ANN, "one").await.unwrap();
    assert_eq!(added.notes.brought, 1);
    assert!(added.started, "the song that was brought started");
    let titles: Vec<_> = data
        .queue(G)
        .entries()
        .iter()
        .map(|e| e.meta.as_ref().and_then(|m| m.title.clone()).unwrap())
        .collect();
    assert_eq!(titles, ["old", "one"]);
}

#[tokio::test]
async fn a_song_is_not_queued_while_a_game_owns_playback() {
    let data = playing(PlayMode::Linear);
    data.claim_playback(G, PlaybackOwner::FinishLyrics).unwrap();
    let refused = chained(&data, ANN, "one").await.unwrap_err();
    assert!(matches!(refused, Refusal::Failed(_)), "{refused:?}");
    assert_eq!(data.queue(G).len(), 0);
}
