use super::{
    added_reply, cut_reply, list_line, matching, notes, pick, playlist, say_on, song_found,
    song_line, song_lines, songs_of, suggestions, title_of, youtube_songs, Cut, Gathered, Pick,
};
use crate::db::playlist::{Added, PlaylistSummary, SavedSong};
use crate::messaging::messages::{
    playlist_added, playlist_already, playlist_changed, playlist_created, playlist_deleted,
    playlist_load_cut, playlist_loaded, playlist_made_and_added, playlist_no_songs,
    playlist_no_such_song, playlist_removed, playlist_several_fit, playlist_taken,
    playlist_unknown,
};
use crate::messaging::test_support::{FakeReplies, ReplyOp};
use crack_testing::ResolvedTrack;
use crack_types::{Hint, QueryType};
use songbird::input::AuxMetadata;
use std::time::Duration;

fn hint(title: &str, id: Option<&str>) -> Hint {
    Hint {
        title: title.to_owned(),
        artists: Vec::new(),
        album: None,
        duration: None,
        cover: None,
        spotify_id: id.map(str::to_owned),
    }
}

#[test]
fn it_registers_every_subcommand() {
    let command = playlist();
    assert!(command.subcommand_required);
    let mut names: Vec<&str> = command
        .subcommands
        .iter()
        .map(|c| c.name.as_ref())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "addto",
            "create",
            "delete",
            "get",
            "list",
            "loadspotify",
            "play",
            "remove"
        ]
    );
    for sub in &command.subcommands {
        assert!(sub.slash_action.is_some(), "{}", sub.name);
        assert!(sub.guild_only && !sub.checks.is_empty(), "{}", sub.name);
        let completes = sub
            .parameters
            .iter()
            .any(|p| p.name == "name" && p.autocomplete_callback.is_some());
        assert_eq!(
            completes,
            ["addto", "delete", "get", "loadspotify", "play", "remove"]
                .contains(&sub.name.as_ref()),
            "{}",
            sub.name
        );
    }
}

/// A text command cannot be answered privately, and the lists are private.
#[test]
fn no_playlist_command_can_be_typed_as_text() {
    let command = playlist();
    for command in std::iter::once(&command).chain(&command.subcommands) {
        assert!(command.prefix_action.is_none(), "{}", command.name);
        assert!(command
            .subcommands
            .iter()
            .all(|c| c.prefix_action.is_none()));
    }
}

fn outcome(created: bool, added: usize, already: usize) -> Added {
    Added {
        created,
        added,
        already,
    }
}

#[test]
fn each_way_of_adding_has_its_own_reply() {
    for (added, reply) in [
        (outcome(true, 1, 0), "📃 Made **mix** and added **Song**."),
        (outcome(false, 1, 0), "📃 Added **Song** to **mix**."),
        (outcome(false, 0, 1), "**Song** is already in **mix**."),
        (
            outcome(true, 3, 0),
            "📃 Saved 3 songs as **mix**. `/playlist play` queues them.",
        ),
        (outcome(false, 3, 0), "📃 Added 3 songs to **mix**."),
        (
            outcome(false, 2, 2),
            "📃 Added 2 songs to **mix**. 2 were already there.",
        ),
        (
            outcome(false, 1, 1),
            "📃 Added 1 song to **mix**. 1 was already there.",
        ),
        (outcome(false, 0, 4), "All 4 songs are already in **mix**."),
    ] {
        assert_eq!(added_reply(added, "Song", "mix"), reply, "{added:?}");
    }
    assert_eq!(
        added_reply(outcome(false, 2, 0), "Song", "@n"),
        "📃 Added 2 songs to **\\@n**."
    );
    assert_eq!(
        added_reply(outcome(false, 0, 2), "Song", "@n"),
        "All 2 songs are already in **\\@n**."
    );
}

#[test]
fn a_cut_says_the_total_only_when_it_is_known() {
    assert_eq!(
        cut_reply(Cut::Of {
            kept: 300,
            total: 412
        }),
        "⚠️ Took the first **300 of 412** songs: that's the most I take from one playlist at a time."
    );
    assert_eq!(
        cut_reply(Cut::First(300)),
        "⚠️ Took the first **300** songs: that's the most I take from one playlist at a time."
    );
}

/// A playlist page entry. `own`: its metadata carries the link too.
fn entry(title: &str, own: bool) -> ResolvedTrack<'static> {
    let link = format!("https://youtu.be/{title}");
    let meta = AuxMetadata {
        title: Some(title.to_owned()),
        source_url: own.then(|| link.clone()),
        ..AuxMetadata::default()
    };
    ResolvedTrack::default()
        .with_query(QueryType::VideoLink(link))
        .with_metadata(meta)
}

fn saved(gathered: &Gathered) -> Vec<(Option<String>, Option<String>)> {
    gathered
        .songs
        .iter()
        .map(|song| (song.metadata().title, song.metadata().source_url))
        .collect()
}

fn link(title: &str) -> (Option<String>, Option<String>) {
    (
        Some(title.to_owned()),
        Some(format!("https://youtu.be/{title}")),
    )
}

#[test]
fn a_youtube_list_over_the_limit_is_cut_in_order() {
    let tracks = ["a", "b", "c"].map(|t| entry(t, true)).to_vec();
    let gathered = youtube_songs(tracks, 2);
    assert_eq!(saved(&gathered), [link("a"), link("b")]);
    assert_eq!(gathered.cut, Some(Cut::First(2)));
    assert_eq!(gathered.linkless, 0);
}

#[test]
fn a_youtube_list_at_the_limit_is_whole() {
    let tracks = ["a", "b"].map(|t| entry(t, true)).to_vec();
    let gathered = youtube_songs(tracks, 2);
    assert_eq!(saved(&gathered), [link("a"), link("b")]);
    assert_eq!(gathered.cut, None);
}

#[test]
fn a_youtube_entry_with_no_link_of_its_own_takes_the_entrys() {
    let gathered = youtube_songs(vec![entry("a", false)], 2);
    assert_eq!(saved(&gathered), [link("a")]);
    assert_eq!(gathered.linkless, 0);
}

#[test]
fn what_was_left_out_is_said_after_the_result() {
    assert!(notes(0, None).is_empty());
    assert_eq!(notes(1, None), ["⚠️ Left out 1 song with no lasting link."]);
    assert_eq!(
        notes(3, Some(Cut::First(2))),
        [
            "⚠️ Left out 3 songs with no lasting link.".to_owned(),
            cut_reply(Cut::First(2))
        ]
    );
}

#[test]
fn a_found_song_takes_the_found_link_only_when_it_has_none() {
    let meta = |link: Option<&str>| AuxMetadata {
        title: Some("T".into()),
        source_url: link.map(str::to_owned),
        ..AuxMetadata::default()
    };
    let link = |song: Option<SavedSong>| song.and_then(|s| s.metadata().source_url);
    let found = Some("https://youtu.be/found");
    assert_eq!(link(song_found(Some(meta(None)), found)).as_deref(), found);
    assert_eq!(
        link(song_found(Some(meta(Some("https://youtu.be/own"))), found)).as_deref(),
        Some("https://youtu.be/own")
    );
    assert_eq!(link(song_found(None, found)).as_deref(), found);
    assert_eq!(song_found(Some(meta(None)), None), None);
    let upload = "https://cdn.discordapp.com/attachments/1/2/a.mp3";
    assert_eq!(song_found(Some(meta(None)), Some(upload)), None);
}

/// `addto` takes a name, and may take a search or link and another list.
#[test]
fn addto_takes_a_song_and_a_playlist_as_options() {
    let command = playlist();
    let addto = command
        .subcommands
        .iter()
        .find(|c| c.name == "addto")
        .unwrap();
    let params: Vec<(&str, bool, bool)> = addto
        .parameters
        .iter()
        .map(|p| {
            (
                p.name.as_ref(),
                p.required,
                p.autocomplete_callback.is_some(),
            )
        })
        .collect();
    assert_eq!(
        params,
        [
            ("name", true, true),
            ("song", false, false),
            ("playlist", false, true)
        ]
    );
}

#[test]
fn a_blank_title_falls_back_to_the_track_then_untitled() {
    let meta = |title: Option<&str>, track: Option<&str>| AuxMetadata {
        title: title.map(str::to_owned),
        track: track.map(str::to_owned),
        ..AuxMetadata::default()
    };
    assert_eq!(title_of(&meta(Some("Title"), Some("Track"))), "Title");
    assert_eq!(title_of(&meta(Some("  "), Some("Track"))), "Track");
    assert_eq!(title_of(&meta(None, Some(""))), "(untitled)");
}

#[test]
fn long_names_and_titles_are_cut() {
    let name = "n".repeat(101);
    let summary = PlaylistSummary {
        name: name.clone(),
        songs: 1,
    };
    assert_eq!(
        list_line(&summary),
        format!("**{}…** · 1 song", "n".repeat(100))
    );
    let long = SavedSong::from_hint(&hint(&"t".repeat(61), None));
    assert_eq!(song_line(1, &long), format!("`1.` {}…", "t".repeat(60)));
    assert_eq!(
        playlist_unknown(&name),
        format!(
            "You don't have a playlist called **{}…**. `/playlist list` shows yours.",
            "n".repeat(100)
        )
    );
}

#[test]
fn songs_are_numbered_from_one() {
    let songs = [
        SavedSong::from_hint(&hint("First", None)),
        SavedSong::from_hint(&hint("Second", None)),
    ];
    assert_eq!(song_lines(&songs), "`1.` First\n`2.` Second");
}

#[test]
fn only_lists_that_match_are_offered() {
    let names = |all: &[&str]| all.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        matching(names(&["Road Trip", "gym", "ROADS"]), "road"),
        ["Road Trip", "ROADS"]
    );
    let many: Vec<String> = (0..30).map(|i| format!("list {i}")).collect();
    assert_eq!(matching(many, "").len(), 25);
    // Discord refuses a choice that is empty or over 100 characters.
    let long = "é".repeat(101);
    let fits = "é".repeat(100);
    assert_eq!(
        matching(names(&[&long, "", &fits]), ""),
        std::slice::from_ref(&fits)
    );
}

#[test]
fn song_lines_escape_titles() {
    let song = SavedSong::from_playing(&AuxMetadata {
        title: Some("a*b @everyone [x](y)".into()),
        source_url: Some("https://example.com/a_(1)".into()),
        duration: Some(Duration::from_secs(187)),
        ..AuxMetadata::default()
    })
    .expect("a lasting link");
    assert_eq!(
        song_line(1, &song),
        "`1.` [a\\*b \\@everyone \\[x\\](y)](https://example.com/a_%281%29) `3:07`"
    );
}

#[test]
fn a_song_line_without_link_or_length() {
    let song = SavedSong::from_hint(&hint("Song", None));
    assert_eq!(song_line(2, &song), "`2.` Song");
}

#[test]
fn one_song_and_many_songs() {
    let summary = |songs| PlaylistSummary {
        name: "a*b".into(),
        songs,
    };
    assert_eq!(list_line(&summary(1)), "**a\\*b** · 1 song");
    assert_eq!(list_line(&summary(12)), "**a\\*b** · 12 songs");
    assert_eq!(list_line(&summary(0)), "**a\\*b** · 0 songs");
    assert_eq!(
        playlist_loaded(1, "mix"),
        "📃 Saved 1 song as **mix**. `/playlist play` queues it."
    );
    assert_eq!(
        playlist_loaded(3, "mix"),
        "📃 Saved 3 songs as **mix**. `/playlist play` queues them."
    );
    assert_eq!(
        playlist_load_cut(300, 412),
        "⚠️ Took the first **300 of 412** songs: that's the most I take from one playlist at a time."
    );
}

#[test]
fn replies_escape_names_and_titles() {
    let (name, title) = ("@n", "*t*");
    let (n, t) = ("**\\@n**", "**\\*t\\***");
    assert_eq!(
        playlist_created(name),
        format!(
            "📃 Made {n}. `/playlist addto` puts songs in: the one playing, a search or a link."
        )
    );
    assert_eq!(
        playlist_taken(name),
        format!("You already have a playlist called {n}.")
    );
    assert_eq!(playlist_added(title, name), format!("📃 Added {t} to {n}."));
    assert_eq!(
        playlist_made_and_added(name, title),
        format!("📃 Made {n} and added {t}.")
    );
    assert_eq!(
        playlist_already(title, name),
        format!("{t} is already in {n}.")
    );
    assert_eq!(
        playlist_unknown(name),
        format!("You don't have a playlist called {n}. `/playlist list` shows yours.")
    );
    assert_eq!(
        playlist_no_songs(name),
        format!("{n} has no songs yet. `/playlist addto` puts songs in: the one playing, a search or a link.")
    );
    assert_eq!(playlist_deleted(name), format!("🗑️ Deleted {n}."));
    assert!(playlist_loaded(2, name).contains(n));
}

#[test]
fn a_resolved_song_or_listing_becomes_songs() {
    let one = hint("One", Some("abc"));
    let two = hint("Two", None);
    assert_eq!(
        songs_of(&QueryType::Song(one.clone()), "typed"),
        [SavedSong::from_hint(&one)]
    );
    assert_eq!(
        songs_of(&QueryType::Songs(vec![one.clone(), two.clone()]), "typed"),
        [SavedSong::from_hint(&one), SavedSong::from_hint(&two)]
    );
    assert!(songs_of(&QueryType::None, "typed").is_empty());
}

#[test]
fn a_link_already_read_keeps_its_own_link_or_the_typed_one() {
    let typed = "https://example.com/typed";
    let read = |link: Option<&str>| {
        let ytdl = crack_types::ytdl_for_url(reqwest::Client::new(), typed).unwrap();
        let meta = AuxMetadata {
            title: Some("T".into()),
            source_url: link.map(str::to_owned),
            ..AuxMetadata::default()
        };
        songs_of(&QueryType::NewYoutubeDl((ytdl, meta)), typed)
            .into_iter()
            .filter_map(|song| song.metadata().source_url)
            .collect::<Vec<_>>()
    };
    assert_eq!(read(None), [typed]);
    assert_eq!(
        read(Some("https://example.com/own")),
        ["https://example.com/own"]
    );
}

/// `remove` takes both, and completes both.
#[test]
fn remove_takes_a_name_and_a_song() {
    let command = playlist();
    let remove = command
        .subcommands
        .iter()
        .find(|c| c.name == "remove")
        .unwrap();
    let params: Vec<(&str, bool, bool)> = remove
        .parameters
        .iter()
        .map(|p| {
            (
                p.name.as_ref(),
                p.required,
                p.autocomplete_callback.is_some(),
            )
        })
        .collect();
    assert_eq!(params, [("name", true, true), ("song", true, true)]);
}

fn titled(title: &str, artist: Option<&str>) -> SavedSong {
    SavedSong::from_playing(&AuxMetadata {
        title: Some(title.to_owned()),
        artist: artist.map(str::to_owned),
        source_url: Some(format!("https://example.com/{}", title.replace(' ', "_"))),
        ..AuxMetadata::default()
    })
    .expect("a lasting link")
}

fn titled_all(titles: &[&str]) -> Vec<SavedSong> {
    titles.iter().map(|title| titled(title, None)).collect()
}

#[test]
fn a_number_is_a_place_counted_from_one() {
    let songs = titled_all(&["3", "Two", "Three"]);
    assert_eq!(pick(&songs, "1"), Pick::One(0));
    assert_eq!(pick(&songs, " 3 "), Pick::One(2));
    assert_eq!(pick(&songs, "4"), Pick::None);
}

#[test]
fn a_number_with_no_such_place_is_read_as_words() {
    let songs = titled_all(&["Intro", "1999"]);
    assert_eq!(pick(&songs, "1999"), Pick::One(1));
    assert_eq!(pick(&songs, "0"), Pick::None);
}

#[test]
fn words_match_the_title_or_artist_whatever_the_case() {
    let songs = [titled("Intro", None), titled("Creep", Some("Radiohead"))];
    assert_eq!(pick(&songs, "REE"), Pick::One(1));
    assert_eq!(pick(&songs, "radio"), Pick::One(1));
    assert_eq!(pick(&songs, "Radiohead Creep"), Pick::One(1));
}

#[test]
fn an_exact_title_wins_over_a_partial_one() {
    let songs = titled_all(&["Bad Romance", "bad", "Too Bad"]);
    assert_eq!(pick(&songs, "Bad"), Pick::One(1));
}

/// A Spotify song is shown as `Artist - Track`: its track name is its title.
#[test]
fn a_track_name_counts_as_an_exact_title() {
    let songs = [
        SavedSong::from_hint(&hint("Bad Romance", None)),
        SavedSong::from_hint(&Hint {
            artists: vec!["Michael Jackson".into()],
            ..hint("Bad", None)
        }),
    ];
    assert_eq!(pick(&songs, "bad"), Pick::One(1));
}

#[test]
fn several_songs_that_fit_are_counted() {
    let songs = titled_all(&["Bad Romance", "Too Bad", "Good"]);
    assert_eq!(pick(&songs, "bad"), Pick::Many(2));
    let two_exact = [titled("Bad", Some("A")), titled("Bad", Some("B"))];
    assert_eq!(pick(&two_exact, "bad"), Pick::Many(2));
}

#[test]
fn repeats_of_one_song_give_the_first() {
    let songs = titled_all(&["Other", "Again", "Again"]);
    assert_eq!(pick(&songs, "again"), Pick::One(1));
}

#[test]
fn words_that_fit_nothing_pick_nothing() {
    let songs = titled_all(&["One"]);
    assert_eq!(pick(&songs, "two"), Pick::None);
    assert_eq!(pick(&songs, "  "), Pick::None);
    assert_eq!(pick(&[], "1"), Pick::None);
}

fn offered(labels: &[(&str, &str)]) -> Vec<(String, String)> {
    labels
        .iter()
        .map(|(label, value)| ((*label).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn suggestions_keep_their_numbers_when_filtered() {
    let songs = [
        titled("Intro", None),
        titled("Creep", Some("Radiohead")),
        titled("*Creeping*", None),
    ];
    assert_eq!(
        suggestions(&songs, ""),
        offered(&[("1. Intro", "1"), ("2. Creep", "2"), ("3. *Creeping*", "3")])
    );
    assert_eq!(
        suggestions(&songs, "CREE"),
        offered(&[("2. Creep", "2"), ("3. *Creeping*", "3")])
    );
    assert_eq!(suggestions(&songs, "radio"), offered(&[("2. Creep", "2")]));
    assert_eq!(suggestions(&songs, "3"), offered(&[("3. *Creeping*", "3")]));
}

#[test]
fn suggestions_fit_what_discord_takes() {
    let many: Vec<SavedSong> = (0..30).map(|i| titled(&format!("s{i}"), None)).collect();
    assert_eq!(suggestions(&many, "").len(), 25);
    let long = [titled(&"é".repeat(200), None)];
    let label = &suggestions(&long, "")[0].0;
    assert_eq!(label.chars().count(), 100);
    assert_eq!(*label, format!("1. {}…", "é".repeat(96)));
}

#[test]
fn removing_has_its_own_replies() {
    let (name, title) = ("@n", "*t*");
    let n = "**\\@n**";
    assert_eq!(
        playlist_removed(title, name),
        format!("🗑️ Removed **\\*t\\*** from {n}.")
    );
    assert_eq!(
        playlist_no_such_song(name),
        format!("{n} has no song like that. `/playlist get` shows what's in it.")
    );
    assert_eq!(
        playlist_several_fit(3, name),
        format!("That fits 3 songs in {n}. Pick one from the suggestions, or give its number from `/playlist get`.")
    );
    assert_eq!(
        playlist_changed(name),
        format!("{n} changed just now, so nothing was removed. Try again.")
    );
}

#[test]
fn words_are_found_one_by_one_in_any_order() {
    let songs = [
        SavedSong::from_hint(&Hint {
            artists: vec!["OBNX".into()],
            ..hint("March of Death", None)
        }),
        titled("Creep", Some("Radiohead")),
    ];
    for wanted in ["obnx march of death", "death OBNX", "march  obnx"] {
        assert_eq!(pick(&songs, wanted), Pick::One(0), "{wanted}");
        assert_eq!(suggestions(&songs, wanted)[0].1, "1", "{wanted}");
    }
    assert_eq!(pick(&songs, "creep radiohead"), Pick::One(1));
    assert_eq!(pick(&songs, "obnx march of life"), Pick::None);
    assert!(suggestions(&songs, "obnx march of life").is_empty());
}

#[test]
fn an_exact_title_ignores_extra_spaces() {
    let songs = titled_all(&["Too  Bad Again", "Too   Bad"]);
    assert_eq!(pick(&songs, "too bad"), Pick::One(1));
    assert_eq!(pick(&songs, " too    bad "), Pick::One(1));
}

#[test]
fn a_number_never_matches_inside_words() {
    let songs = [
        titled("One", None),
        titled("Two", None),
        titled("Sugar", Some("Maroon 5")),
        titled("Summer of 1999", None),
    ];
    assert_eq!(pick(&songs, "5"), Pick::None);
    assert_eq!(pick(&songs, "1999"), Pick::None);
    let called = titled_all(&["Intro", "1999"]);
    assert_eq!(pick(&called, "1999"), Pick::One(1));
}

#[test]
fn marks_alone_match_only_an_exact_title() {
    let songs = titled_all(&["Jay-Z ** \u{1F525}", "Other - Song"]);
    for wanted in ["-", "**", "\u{1F525}", "- **"] {
        assert_eq!(pick(&songs, wanted), Pick::None, "{wanted}");
    }
    let called = titled_all(&["a - b", "-"]);
    assert_eq!(pick(&called, "-"), Pick::One(1));
}

/// The lists are private: what `say` sends is the caller's alone.
#[tokio::test]
async fn replies_are_sent_privately() {
    let replies = FakeReplies::default();
    say_on(&replies, "a list".to_owned()).await.unwrap();
    assert!(matches!(
        replies.ops().as_slice(),
        [ReplyOp::Send { ephemeral: true, text }] if text.contains("a list")
    ));
}
