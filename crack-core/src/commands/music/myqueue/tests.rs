use super::{
    bring_in_mode, bring_say, cleared_reply, created_reply, myqueue, queue_choices, queue_name,
    removed_reply, renamed_reply, saved_reply, say_on, show_lines, switched_reply, Asked, BringSay,
};
use crate::commands::commands_to_register;
use crate::messaging::test_support::{FakeReplies, ReplyOp};
use crack_music::music::audit::Actor;
use crack_music::music::door::Brought;
use crack_music::music::mine::{Cleared, Created, NowPlaying, Removed, Saved, Switched};
use crack_music::music::moves::Moved;
use crack_music::music::ops::test_support::test_music_data_in;
use crack_music::music::play_order::PlayMode;
use crack_music::music::shelf::{PersonQueue, Shelf, StoredQueue, Whereabouts};
use crack_music::saved_song::SavedSong;
use serenity::all::{ChannelId, GuildId, UserId};
use songbird::input::AuxMetadata;
use uuid::Uuid;

const HERE: GuildId = GuildId::new(1);
const THERE: GuildId = GuildId::new(2);
const ME: UserId = UserId::new(7);

fn song(n: usize) -> SavedSong {
    SavedSong::from_playing(&AuxMetadata {
        title: Some(format!("song {n}")),
        source_url: Some(format!("https://example.invalid/{n}")),
        ..AuxMetadata::default()
    })
    .expect("a lasting link")
}

fn songs(n: usize) -> Vec<SavedSong> {
    (1..=n).map(song).collect()
}

fn queue(name: Option<&str>, at: Whereabouts) -> PersonQueue {
    PersonQueue {
        id: Uuid::new_v4(),
        name: name.map(str::to_owned),
        at,
    }
}

fn parked(n: usize) -> Whereabouts {
    Whereabouts::Parked {
        songs: songs(n),
        was_in: None,
        finishing: None,
    }
}

/// An active queue of `n` songs in `guild` in the slot, then the parked
/// `waiting`, each a name and a size.
fn shelf(guild: GuildId, n: usize, waiting: &[(Option<&str>, usize)]) -> Shelf {
    let stored = waiting
        .iter()
        .map(|(name, n)| StoredQueue {
            id: Uuid::new_v4(),
            name: name.map(str::to_owned),
            songs: songs(*n),
            guild_id: None,
        })
        .collect();
    let mut shelf = Shelf::from_stored(ME, 5, stored);
    shelf.start(None, guild).expect("the slot is free");
    shelf.seen(songs(n));
    shelf
}

#[test]
fn every_myqueue_command_is_slash_only_and_checked() {
    let command = myqueue();
    let mut names: Vec<_> = command
        .subcommands
        .iter()
        .map(|c| c.name.as_ref())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["clear", "here", "new", "remove", "rename", "save", "show", "switch"]
    );
    assert!(command.prefix_action.is_none());
    for sub in &command.subcommands {
        assert!(sub.slash_action.is_some(), "{}", sub.name);
        // A text command cannot be answered privately.
        assert!(sub.prefix_action.is_none(), "{}", sub.name);
        assert!(sub.guild_only && !sub.checks.is_empty(), "{}", sub.name);
    }
    assert!(commands_to_register().iter().any(|c| c.name == "myqueue"));
}

#[test]
fn play_takes_its_query_or_nothing_and_playnext_needs_one() {
    let commands = commands_to_register();
    let option = |command: &str| {
        let command = commands.iter().find(|c| c.name == command).expect("there");
        let query = &command.parameters[0];
        (query.required, query.autocomplete_callback.is_some())
    };
    assert_eq!(option("play"), (false, true));
    assert!(option("playnext").0);
}

#[test]
fn saving_is_described_as_keeping_a_queue_to_bring_back() {
    let command = myqueue();
    let save = command.subcommands.iter().find(|c| c.name == "save");
    assert_eq!(
        save.and_then(|c| c.description.as_deref()),
        Some("Save your queue, to bring it back anywhere.")
    );
}

#[tokio::test]
async fn replies_are_sent_privately() {
    let replies = FakeReplies::default();
    say_on(&replies, "a queue".to_owned()).await.unwrap();
    assert!(matches!(
        replies.ops().as_slice(),
        [ReplyOp::Send { ephemeral: true, text }] if text.contains("a queue")
    ));
}

#[test]
fn an_empty_play_says_what_came() {
    let say = |text: &str, note: Option<&str>| BringSay::Say {
        text: text.to_owned(),
        note: note.map(str::to_owned),
        resume: false,
    };
    let songs = |count, stayed| Brought::Songs { count, stayed };
    for (brought, paused, expected) in [
        (songs(1, 0), false, say("Brought your 1 song here.", None)),
        (
            songs(3, 1),
            false,
            say(
                "Brought your 3 songs here.",
                Some("1 uploaded file stayed behind."),
            ),
        ),
        (
            songs(0, 2),
            false,
            say(
                "Nothing could be brought here.",
                Some("2 uploaded files stayed behind."),
            ),
        ),
        (
            Brought::EmptyInFront,
            false,
            say(
                "Your current queue is empty. `/myqueue switch` brings back a saved one.",
                None,
            ),
        ),
        (Brought::EmptyInFront, true, BringSay::Resume),
        (
            Brought::AlreadyHere,
            false,
            say("Your queue is already playing here.", None),
        ),
        (Brought::AlreadyHere, true, BringSay::Resume),
        (
            Brought::Nothing,
            false,
            say("There's nothing to play. Try `/play` with a song.", None),
        ),
        (Brought::Nothing, true, BringSay::Resume),
    ] {
        assert_eq!(
            bring_say(brought, paused, Asked::Play),
            expected,
            "{brought:?} {paused}"
        );
    }
    // Songs brought to a paused room are not left unheard, however they were
    // asked for.
    for asked in [Asked::Play, Asked::MyQueue] {
        let BringSay::Say { resume, .. } = bring_say(songs(2, 0), true, asked) else {
            panic!("the songs are told of");
        };
        assert!(resume, "{asked:?}");
    }
    // `/play` gets a paused room playing also when every song stayed behind.
    for (asked, resumes) in [(Asked::Play, true), (Asked::MyQueue, false)] {
        let BringSay::Say { resume, .. } = bring_say(songs(0, 2), true, asked) else {
            panic!("told of");
        };
        assert_eq!(resume, resumes, "{asked:?}");
    }
    // `/myqueue here` is about the caller's queue: with none to bring, the
    // room's music is left alone.
    assert_eq!(
        bring_say(Brought::Nothing, true, Asked::MyQueue),
        say("There's nothing to play. Try `/play` with a song.", None)
    );
    assert_eq!(
        bring_say(Brought::AlreadyHere, true, Asked::MyQueue),
        BringSay::Resume
    );
}

#[test]
fn show_says_where_each_queue_is_and_lists_ten_songs() {
    let mine = shelf(HERE, 12, &[(Some("road_trip"), 1)]);
    let lines = show_lines(&mine, HERE, None).unwrap();
    let (front, behind) = lines.split_once("\n\n").unwrap();
    let front: Vec<&str> = front.lines().collect();
    assert_eq!(
        front[0],
        "**Your queue** · playing in this server · 12 songs"
    );
    assert_eq!(front.len(), 12);
    assert!(front[1].starts_with("`1.` [song 1]"), "{}", front[1]);
    assert!(front[10].starts_with("`10.` "), "{}", front[10]);
    assert_eq!(front[11], "…and 2 more");
    assert!(
        behind.starts_with("**road\\_trip** · saved · 1 song\n`1.` "),
        "{behind}"
    );

    let lines = show_lines(&mine, THERE, None).unwrap();
    assert!(
        lines.starts_with("**Your queue** · playing in another server · 12 songs"),
        "{lines}"
    );
    assert_eq!(show_lines(&Shelf::new(ME, 2), HERE, None), None);
}

#[test]
fn a_new_queue_says_what_it_cost() {
    let made = |dropped| Created::Made { dropped };
    let plain = "Made a new queue. `/play` with a song adds to it.";
    assert_eq!(created_reply(&made(None), None, 2), plain);
    assert_eq!(
        created_reply(&made(Some(queue(None, parked(0)))), None, 2),
        plain
    );
    assert_eq!(
        created_reply(&made(Some(queue(None, parked(2)))), Some("a_b"), 2),
        "Made the queue **a\\_b**. `/play` with a song adds to it.\n\
         Your oldest saved queue (2 songs) was dropped to make room. \
         You can keep 2: see `/myqueue show`."
    );
    assert_eq!(
        created_reply(&Created::Playing, Some("x"), 2),
        "Your queue is playing. Use `/myqueue save` first."
    );
}

#[test]
fn saving_says_how_many_songs_and_uploads() {
    let now = |songs, stayed| Saved::Now {
        moved: Moved {
            songs,
            stayed,
            copied: false,
        },
        from: HERE,
    };
    let copied = Saved::Now {
        moved: Moved {
            songs: 2,
            stayed: 1,
            copied: true,
        },
        from: HERE,
    };
    assert_eq!(
        saved_reply(copied, HERE),
        "Saved your queue (2 songs).\nA copy keeps playing there.\n\
         1 uploaded file stayed behind."
    );
    for (saved, reply) in [
        (now(3, 0), "Saved your queue (3 songs)."),
        (
            now(1, 1),
            "Saved your queue (1 song).\n1 uploaded file stayed behind.",
        ),
        (
            now(0, 2),
            "There was nothing left to save.\n2 uploaded files stayed behind.",
        ),
        (Saved::Already, "Your queue is already saved."),
        (
            Saved::Finishing { there: HERE },
            "Your song is finishing in this room. `/play` brings it here before it ends.",
        ),
        (
            Saved::Finishing { there: THERE },
            "Your song is finishing in the other room. `/play` brings it here before it ends.",
        ),
        (
            Saved::NoQueue,
            "You have no queue yet. `/play` with a song starts one.",
        ),
    ] {
        assert_eq!(saved_reply(saved, HERE), reply, "{saved:?}");
    }
}

#[test]
fn switching_says_what_is_current_and_what_was_saved() {
    let to = |saved| Switched::To {
        to: queue(Some("mix"), parked(2)),
        saved,
    };
    let switched = "Switched to **mix** (2 songs). `/play` on its own plays it.";
    assert_eq!(switched_reply(&to(None)), switched);
    let moved = Moved {
        songs: 1,
        stayed: 0,
        copied: false,
    };
    assert_eq!(
        switched_reply(&to(Some((moved, HERE)))),
        format!("{switched}\nSaved your other queue (1 song).")
    );
    let moved = Moved {
        songs: 0,
        stayed: 1,
        copied: false,
    };
    assert_eq!(
        switched_reply(&to(Some((moved, HERE)))),
        format!("{switched}\n1 uploaded file stayed behind.")
    );
    let moved = Moved {
        songs: 3,
        stayed: 0,
        copied: true,
    };
    assert_eq!(
        switched_reply(&to(Some((moved, HERE)))),
        format!("{switched}\nSaved your other queue (3 songs).\nA copy keeps playing there.")
    );
    assert_eq!(
        switched_reply(&Switched::Current),
        "That's already your current queue."
    );
    assert_eq!(
        switched_reply(&Switched::Unknown),
        "You don't have that queue."
    );
}

#[test]
fn renaming_removing_and_clearing_have_their_replies() {
    assert_eq!(renamed_reply(true, "a*"), "Renamed your queue to **a\\***.");
    let none = "You have no queue yet. `/play` with a song starts one.";
    assert_eq!(renamed_reply(false, "a"), none);

    let removed = Removed::Song {
        song: song(4),
        from: None,
    };
    assert_eq!(
        removed_reply(&removed),
        "Removed **song 4** from your queue."
    );
    assert_eq!(
        removed_reply(&Removed::NoSuch),
        "Your queue has no song with that number. `/myqueue show` numbers them."
    );
    assert_eq!(removed_reply(&Removed::NoQueue), none);

    let gone = |songs| Cleared::Gone {
        songs,
        from: None,
        copy: false,
    };
    assert_eq!(cleared_reply(gone(0)), "Cleared your queue.");
    assert_eq!(cleared_reply(gone(1)), "Cleared your queue: 1 song gone.");
    assert_eq!(cleared_reply(gone(4)), "Cleared your queue: 4 songs gone.");
    assert_eq!(cleared_reply(Cleared::NoQueue), none);
}

#[test]
fn only_waiting_queues_are_offered_by_name_and_size() {
    let mine = shelf(HERE, 3, &[(Some("Road"), 2), (None, 1)]);
    let ids: Vec<String> = mine.queues().map(|q| q.id.to_string()).collect();
    let choices = |partial: &str| queue_choices(&mine, partial);
    assert_eq!(
        choices(""),
        [
            ("Road · 2 songs".to_owned(), ids[1].clone()),
            ("Your queue · 1 song".to_owned(), ids[2].clone()),
        ]
    );
    assert_eq!(choices("roa").len(), 1);
    assert!(choices("zzz").is_empty());
}

#[test]
fn a_queues_name_is_one_line_of_at_most_100() {
    assert_eq!(queue_name(" a\nb ").unwrap(), "a b");
    let long = queue_name(&"x".repeat(101)).unwrap_err();
    assert_eq!(long.to_string(), "A queue's name has 1 to 100 characters.");
}

/// A queue brought by an empty play is put down in the server's play mode.
#[tokio::test]
async fn an_empty_play_sets_the_servers_play_mode() {
    let data = test_music_data_in(ChannelId::new(5));
    let actor = Actor::web(ME, "test");
    let brought = bring_in_mode(&data, ME, HERE, actor, PlayMode::RoundRobin)
        .await
        .unwrap();
    assert_eq!(brought, Brought::Nothing);
    assert_eq!(
        data.queues.existing(HERE).unwrap().mode(),
        PlayMode::RoundRobin
    );
}

#[test]
fn show_puts_the_playing_song_first_without_a_number() {
    let mine = shelf(HERE, 3, &[]);
    let now = |n, listed| NowPlaying {
        song: song(n),
        listed,
    };
    let lines = show_lines(&mine, HERE, Some(&now(1, true))).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert_eq!(
        lines[0],
        "**Your queue** · playing in this server · 3 songs"
    );
    assert!(lines[1].starts_with("▶ [song 1]"), "{}", lines[1]);
    assert!(lines[2].starts_with("`1.` [song 2]"), "{}", lines[2]);
    assert_eq!(lines.len(), 4);
}

/// A song no move would take is beside the listed ones, not one of them.
#[test]
fn show_never_says_no_songs_while_one_plays() {
    let mine = shelf(HERE, 0, &[]);
    let now = NowPlaying {
        song: song(9),
        listed: false,
    };
    let lines = show_lines(&mine, HERE, Some(&now)).unwrap();
    let (header, rest) = lines.split_once('\n').unwrap();
    assert_eq!(header, "**Your queue** · playing in this server · 1 song");
    assert!(rest.starts_with("▶ [song 9]"), "{rest}");
}
