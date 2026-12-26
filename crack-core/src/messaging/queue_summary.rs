//! The collapsed queue message: whose turn comes when, what plays next, and
//! how far through the queue we are. `summarize` is pure; the card is built
//! from it with the full view's own line and length helpers.
use crate::messaging::format::{
    clock, duration_text, http_url, TrackLabel, FIELD_MAX, INLINE_TITLE_MAX,
};
use crate::messaging::interface::{fit_page, track_text, QueueLine};
use crate::messaging::messages::{
    PROGRESS_LOADING, QUEUE_AT_LEAST, QUEUE_AUTOPLAY, QUEUE_NOTHING_IS_PLAYING, QUEUE_NOW_PLAYING,
    QUEUE_REMAINING, QUEUE_TOTAL, QUEUE_TRACK, QUEUE_TURN_ORDER, QUEUE_UP_NEXT,
};
use crack_model::{Card, Field, Footer, Mention};
use crack_music::music::view::{BlockView, QueueEntry, Requester};
use crack_types::discord::ToRef;
use serenity::all::UserId;
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

/// Most people listed in "Turn order"; the rest are counted.
pub const TURNS_MAX: usize = 10;

/// One person's next turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub owner: Requester,
    /// Their next track's place among their own tracks in the queue...
    pub place: usize,
    /// ...out of all of them, played and still to play.
    pub of: usize,
    /// `None`: that track is still loading. A track without a title is
    /// `Some("")`, which renders as untitled.
    pub next_title: Option<String>,
}

/// What the collapsed message shows, as numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSummary {
    /// Everyone with upcoming tracks, in the order of their next track.
    pub turns: Vec<Turn>,
    /// The current track's place in the whole queue...
    pub place: usize,
    /// ...out of every track played from a block still in it, the current one
    /// and the upcoming ones.
    pub of: usize,
    pub total: Duration,
    pub remaining: Duration,
    /// Some counted track has no known length: the times are a floor.
    pub at_least: bool,
}

/// A block still in the queue: it holds the current track or tracks to come.
fn in_queue(block: &BlockView) -> bool {
    !block.remaining.is_empty()
}

/// The summary of a queue. `entries` is in play order, `[0]` the current
/// track, `position` how far into it we are. `None`: nothing is playing.
///
/// A turn belongs to the owner of the block its track is in, which is what
/// decides play order; a track moved into someone else's block is theirs.
#[must_use]
pub fn summarize(
    entries: &[QueueEntry],
    blocks: &[BlockView],
    position: Duration,
) -> Option<QueueSummary> {
    let (current, upcoming) = entries.split_first()?;
    let live: Vec<&BlockView> = blocks.iter().filter(|b| in_queue(b)).collect();
    let lane_of: HashMap<Uuid, Requester> = live
        .iter()
        .flat_map(|b| b.remaining.iter().map(|id| (*id, b.owner)))
        .collect();
    let lane = |entry: &QueueEntry| -> Option<Requester> {
        lane_of.get(&entry.id).copied().or(entry.requester)
    };

    let played_all: usize = live.iter().map(|b| b.played_count).sum();
    let mut total: Duration = live.iter().map(|b| b.played_time).sum();
    let mut at_least = live.iter().any(|b| b.played_unknown > 0);
    for entry in entries {
        match entry.duration() {
            Some(d) => total += d,
            None => at_least = true,
        }
    }
    let mut remaining = current
        .duration()
        .unwrap_or_default()
        .saturating_sub(position);
    remaining += upcoming
        .iter()
        .filter_map(QueueEntry::duration)
        .sum::<Duration>();

    // One turn per person, in the order of their first upcoming track.
    let mut turns: Vec<Turn> = Vec::new();
    for entry in upcoming {
        let Some(owner) = lane(entry) else {
            continue;
        };
        if turns.iter().any(|t| t.owner == owner) {
            continue;
        }
        let played: usize = live
            .iter()
            .filter(|b| b.owner == owner)
            .map(|b| b.played_count)
            .sum();
        let holds_current = usize::from(lane(current) == Some(owner));
        let left = upcoming.iter().filter(|e| lane(e) == Some(owner)).count();
        turns.push(Turn {
            owner,
            place: played + holds_current + 1,
            of: played + holds_current + left,
            next_title: entry
                .names_a_song()
                .then(|| entry.title().unwrap_or_default().to_owned()),
        });
    }

    Some(QueueSummary {
        turns,
        place: played_all + 1,
        of: played_all + entries.len(),
        total,
        remaining,
        at_least,
    })
}

/// Who a turn belongs to, as the turn-order lines name them.
fn who_text(owner: Requester) -> String {
    match owner {
        Requester::Auto => QUEUE_AUTOPLAY.to_owned(),
        Requester::User(id) => Mention::User(id.to_ref()).to_string(),
    }
}

/// "Now playing": the full view's text, with where we are in a track of
/// known length (`2:10 / 3:45`), and who asked for it.
fn now_playing_text(current: &QueueEntry, position: Duration) -> String {
    let metadata = current.meta.clone().unwrap_or_default();
    let label = TrackLabel::from_metadata(&metadata);
    let by = current
        .requester
        .map(|owner| format!(" • {}", who_text(owner)))
        .unwrap_or_default();
    let room = FIELD_MAX.saturating_sub(by.chars().count());
    let mut text = match (current.pending, duration_text(label.duration)) {
        (false, Some(length)) => {
            let at = clock(position.min(label.duration.unwrap_or_default()));
            format!("{} • {at} / {length}", label.linked(INLINE_TITLE_MAX))
        },
        _ => track_text(&label, current.pending),
    };
    if text.chars().count() > room {
        // As in the full view: the title alone, never a cut link.
        text = track_text(&TrackLabel { url: None, ..label }, current.pending);
    }
    text + &by
}

/// "Turn order", each title cut so the whole field fits `FIELD_MAX`.
fn turn_order_text(turns: &[Turn]) -> String {
    let shown = &turns[..turns.len().min(TURNS_MAX)];
    let render = |title_max: usize| -> String {
        let mut lines: Vec<String> = shown
            .iter()
            .enumerate()
            .map(|(i, turn)| {
                let who = who_text(turn.owner);
                let title = match &turn.next_title {
                    None => PROGRESS_LOADING.to_owned(),
                    Some(title) => TrackLabel {
                        title: Some(title.clone()),
                        ..TrackLabel::default()
                    }
                    .title_text(title_max),
                };
                format!(
                    "{}. {who}  {:02}/{:02}  {title}",
                    i + 1,
                    turn.place,
                    turn.of
                )
            })
            .collect();
        if turns.len() > shown.len() {
            lines.push(format!("and {} more", turns.len() - shown.len()));
        }
        lines.join("\n")
    };
    // Escaping can double a title, so shorten them all until the field fits.
    (0..=INLINE_TITLE_MAX)
        .rev()
        .map(render)
        .find(|text| text.chars().count() <= FIELD_MAX)
        .unwrap_or_else(|| render(0))
}

/// The footer: `Track 14 of 71 • 4:12:00 total • 3:50:00 remaining`.
fn footer_text(summary: &QueueSummary) -> String {
    let floor = if summary.at_least { QUEUE_AT_LEAST } else { "" };
    format!(
        "{QUEUE_TRACK} {} of {} • {floor}{} {QUEUE_TOTAL} • {floor}{} {QUEUE_REMAINING}",
        summary.place,
        summary.of,
        clock(summary.total),
        clock(summary.remaining),
    )
}

/// The collapsed form of the queue message.
#[must_use]
pub fn create_collapsed_queue_embed(
    entries: &[QueueEntry],
    blocks: &[BlockView],
    position: Duration,
) -> Card {
    let Some(summary) = summarize(entries, blocks, position) else {
        return Card {
            fields: vec![Field {
                name: QUEUE_NOW_PLAYING.to_owned(),
                value: QUEUE_NOTHING_IS_PLAYING.to_owned(),
                inline: false,
            }],
            ..Card::default()
        };
    };
    let current = &entries[0];
    let mut fields = vec![Field {
        name: QUEUE_NOW_PLAYING.to_owned(),
        value: now_playing_text(current, position),
        inline: false,
    }];
    if let Some(next) = entries.get(1) {
        let line = QueueLine {
            number: 1,
            label: TrackLabel::from_metadata(&next.meta.clone().unwrap_or_default()),
            pending: next.pending,
            requester: next.requester_id().unwrap_or(UserId::new(1)),
        };
        fields.push(Field {
            name: QUEUE_UP_NEXT.to_owned(),
            value: fit_page(&[line]).trim_end().to_owned(),
            inline: false,
        });
    }
    if !summary.turns.is_empty() {
        fields.push(Field {
            name: QUEUE_TURN_ORDER.to_owned(),
            value: turn_order_text(&summary.turns),
            inline: false,
        });
    }
    Card {
        thumbnail: http_url(current.meta.as_ref().and_then(|m| m.thumbnail.as_deref()))
            .map(|t| t.to_string()),
        fields,
        footer: Some(Footer {
            text: footer_text(&summary),
            icon_url: None,
        }),
        ..Card::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::interface::create_queue_btns;
    use crack_model::Row;
    use crack_types::QueueForm;
    use serenity::all::UserId;
    use songbird::input::AuxMetadata;
    use uuid::Uuid;

    const A: u64 = 11;
    const B: u64 = 22;
    const C: u64 = 33;

    fn who(n: u64) -> Requester {
        Requester::User(UserId::new(n))
    }

    fn entry(title: &str, owner: Requester, secs: Option<u64>) -> QueueEntry {
        QueueEntry::new(
            Uuid::new_v4(),
            Some(AuxMetadata {
                title: Some(title.to_owned()),
                duration: secs.map(Duration::from_secs),
                ..AuxMetadata::default()
            }),
            Some(owner),
        )
    }

    fn pending(owner: Requester) -> QueueEntry {
        QueueEntry {
            pending: true,
            meta: None,
            ..entry("x", owner, None)
        }
    }

    /// A block holding `entries`, after `played` tracks that have played.
    fn block(owner: Requester, played: usize, entries: &[&QueueEntry]) -> BlockView {
        BlockView {
            id: Uuid::new_v4(),
            owner,
            label: String::new(),
            loading: false,
            played: (0..played)
                .map(|i| entry(&format!("p{i}"), owner, Some(100)))
                .collect(),
            played_count: played,
            played_time: secs(100 * played as u64),
            played_unknown: 0,
            remaining: entries.iter().map(|e| e.id).collect(),
        }
    }

    fn owners(summary: &QueueSummary) -> Vec<Requester> {
        summary.turns.iter().map(|t| t.owner).collect()
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn nothing_playing_is_none() {
        assert!(summarize(&[], &[], Duration::ZERO).is_none());
    }

    #[test]
    fn one_track_and_nothing_upcoming() {
        let a1 = entry("a1", who(A), Some(200));
        let blocks = [block(who(A), 0, &[&a1])];
        let s = summarize(&[a1], &blocks, secs(50)).unwrap();
        assert!(s.turns.is_empty());
        assert_eq!((s.place, s.of), (1, 1));
        assert_eq!(s.remaining, secs(150));
        assert_eq!(s.total, secs(200));
        assert!(!s.at_least);
    }

    #[test]
    fn round_robin_order_gives_turns_in_order_of_next_track() {
        let [a1, b1, c1, a2, c2] = [
            entry("a1", who(A), Some(10)),
            entry("b1", who(B), Some(10)),
            entry("c1", who(C), Some(10)),
            entry("a2", who(A), Some(10)),
            entry("c2", who(C), Some(10)),
        ];
        let blocks = [
            block(who(A), 0, &[&a1, &a2]),
            block(who(B), 0, &[&b1]),
            block(who(C), 0, &[&c1, &c2]),
        ];
        let s = summarize(&[a1, b1, c1, a2, c2], &blocks, Duration::ZERO).unwrap();
        assert_eq!(owners(&s), [who(B), who(C), who(A)]);
        let places: Vec<_> = s.turns.iter().map(|t| (t.place, t.of)).collect();
        // A owns the current track, so a2 is its 2nd of 2.
        assert_eq!(places, [(1, 1), (1, 2), (2, 2)]);
        assert_eq!(s.turns[0].next_title.as_deref(), Some("b1"));
    }

    #[test]
    fn a_person_with_two_blocks_gets_one_line_with_summed_counts() {
        let [x, a1, b1, a2] = [
            entry("x", who(B), Some(10)),
            entry("a1", who(A), Some(10)),
            entry("b1", who(B), Some(10)),
            entry("a2", who(A), Some(10)),
        ];
        let blocks = [
            block(who(B), 0, &[&x, &b1]),
            block(who(A), 2, &[&a1]),
            block(who(A), 1, &[&a2]),
        ];
        let s = summarize(&[x, a1, b1, a2], &blocks, Duration::ZERO).unwrap();
        assert_eq!(owners(&s), [who(A), who(B)]);
        // A: 3 played, 2 left.
        assert_eq!((s.turns[0].place, s.turns[0].of), (4, 5));
        assert_eq!(s.turns[0].next_title.as_deref(), Some("a1"));
        assert_eq!((s.turns[1].place, s.turns[1].of), (2, 2));
    }

    #[test]
    fn counts_after_tracks_have_played() {
        // Six played, the current is the seventh, three left: 10 in all.
        let cur = entry("cur", who(A), Some(100));
        let next: Vec<_> = (0..3)
            .map(|i| entry(&format!("n{i}"), who(A), Some(100)))
            .collect();
        let mut held = vec![&cur];
        held.extend(next.iter());
        let blocks = [block(who(A), 6, &held)];
        let mut entries = vec![cur];
        entries.extend(next);
        let s = summarize(&entries, &blocks, Duration::ZERO).unwrap();
        assert_eq!((s.turns[0].place, s.turns[0].of), (8, 10));
        assert_eq!((s.place, s.of), (7, 10));
        assert_eq!(s.total, secs(1000));
        assert_eq!(s.remaining, secs(400));
    }

    #[test]
    fn a_finished_block_is_not_counted() {
        let cur = entry("cur", who(A), Some(100));
        let mut gone = block(who(B), 5, &[]);
        gone.remaining.clear();
        let blocks = [gone, block(who(A), 0, &[&cur])];
        let s = summarize(&[cur], &blocks, Duration::ZERO).unwrap();
        assert_eq!((s.place, s.of), (1, 1));
    }

    #[test]
    fn a_loading_track_makes_the_times_at_least_and_its_title_none() {
        let a1 = entry("a1", who(A), Some(100));
        let b1 = pending(who(B));
        let blocks = [block(who(A), 0, &[&a1]), block(who(B), 0, &[&b1])];
        let s = summarize(&[a1, b1], &blocks, Duration::ZERO).unwrap();
        assert!(s.at_least);
        assert_eq!(s.turns[0].next_title, None);
        assert_eq!(s.total, secs(100));
    }

    #[test]
    fn a_loading_song_with_a_known_length_counts_and_is_named() {
        let a1 = entry("a1", who(A), Some(100));
        let b1 = QueueEntry {
            pending: true,
            ..entry("b1", who(B), Some(50))
        };
        let blocks = [block(who(A), 0, &[&a1]), block(who(B), 0, &[&b1])];
        let s = summarize(&[a1, b1], &blocks, Duration::ZERO).unwrap();
        assert!(!s.at_least);
        // In both or in neither: a time left longer than the total is absurd.
        assert_eq!((s.total, s.remaining), (secs(150), secs(150)));
        assert_eq!(s.turns[0].next_title.as_deref(), Some("b1"));
    }

    #[test]
    fn a_track_with_no_duration_makes_the_times_at_least() {
        let a1 = entry("a1", who(A), None);
        let blocks = [block(who(A), 0, &[&a1])];
        assert!(summarize(&[a1], &blocks, Duration::ZERO).unwrap().at_least);
    }

    #[test]
    fn position_past_the_duration_saturates() {
        let a1 = entry("a1", who(A), Some(100));
        let b1 = entry("b1", who(B), Some(30));
        let blocks = [block(who(A), 0, &[&a1]), block(who(B), 0, &[&b1])];
        let s = summarize(&[a1, b1], &blocks, secs(500)).unwrap();
        assert_eq!(s.remaining, secs(30));
    }

    #[test]
    fn a_requesterless_track_counts_in_totals_but_has_no_turn() {
        let a1 = entry("a1", who(A), Some(100));
        let mut z = entry("z", who(A), Some(40));
        z.requester = None;
        let s = summarize(
            &[a1.clone(), z],
            &[block(who(A), 0, &[&a1])],
            Duration::ZERO,
        )
        .unwrap();
        assert!(s.turns.is_empty());
        assert_eq!(s.total, secs(140));
        assert_eq!(s.of, 2);
    }

    #[test]
    fn a_block_that_played_more_than_the_cap_still_reports_the_true_place_and_total() {
        use crack_music::music::guild_queue::PLAYED_CAP;
        // 300 tracks of 100 s; 250 have played but only the cap is kept.
        let cur = entry("cur", who(A), Some(100));
        let next: Vec<_> = (0..49)
            .map(|i| entry(&format!("n{i}"), who(A), Some(100)))
            .collect();
        let mut held = vec![&cur];
        held.extend(next.iter());
        let mut live = block(who(A), 250, &held);
        live.played.truncate(PLAYED_CAP);
        assert_eq!(live.played.len(), PLAYED_CAP);
        let mut entries = vec![cur];
        entries.extend(next);
        let s = summarize(&entries, &[live], Duration::ZERO).unwrap();
        assert_eq!((s.place, s.of), (251, 300));
        assert_eq!((s.turns[0].place, s.turns[0].of), (252, 300));
        assert_eq!(s.total, secs(30_000));
        assert!(!s.at_least);
    }

    #[test]
    fn a_played_track_with_no_length_makes_the_times_at_least() {
        let cur = entry("cur", who(A), Some(100));
        let mut live = block(who(A), 3, &[&cur]);
        live.played_unknown = 1;
        let s = summarize(&[cur], &[live], Duration::ZERO).unwrap();
        assert!(s.at_least);
    }

    #[test]
    fn a_track_moved_into_another_persons_block_counts_in_that_persons_turn() {
        // B asked for `b1`, but it was moved into A's block: it plays in A's
        // turn. B's own block holds `b2`.
        let [a1, b1, b2, a2] = [
            entry("a1", who(A), Some(10)),
            entry("b1", who(B), Some(10)),
            entry("b2", who(B), Some(10)),
            entry("a2", who(A), Some(10)),
        ];
        let blocks = [block(who(A), 0, &[&a1, &b1, &a2]), block(who(B), 0, &[&b2])];
        let s = summarize(&[a1, b1, b2, a2], &blocks, Duration::ZERO).unwrap();
        assert_eq!(owners(&s), [who(A), who(B)]);
        // A holds the current track, b1 and a2: the next is its 2nd of 3.
        assert_eq!((s.turns[0].place, s.turns[0].of), (2, 3));
        assert_eq!(s.turns[0].next_title.as_deref(), Some("b1"));
        assert_eq!((s.turns[1].place, s.turns[1].of), (1, 1));
    }

    /// The contract the summary relies on, on a real queue: the current track
    /// is among its block's `remaining`, and a finished block keeps its count.
    async fn real_queue_summaries(mode: crack_music::music::play_order::PlayMode) {
        use crate::music::ops::test_support::{
            fake_player, guard, queue_on, test_music_data, GUILD,
        };
        let music = test_music_data();
        let ids = queue_on(&music, 4).await;
        let queue = music.queues.get(GUILD);
        crate::music::ops::set_mode(&guard(&music).await, mode);
        let summary = |q: &crack_music::music::guild_queue::GuildQueue| {
            summarize(&q.entries(), &q.blocks(), Duration::ZERO).unwrap()
        };
        // Four one-track blocks, none of whom has played.
        let s = summary(&queue);
        assert_eq!((s.place, s.of), (1, 4));

        // The first track ends: its block is finished, and is not counted.
        fake_player(&music).finish(ids[0], Duration::from_secs(1));
        queue.settled().await;
        let s = summary(&queue);
        assert_eq!(queue.entries().len(), 3);
        assert_eq!((s.place, s.of), (1, 3));

        // A removal shrinks the whole.
        let g = guard(&music).await;
        assert!(crate::music::queue::remove_by_id(&g, ids[3]).await);
        drop(g);
        let s = summary(&queue);
        assert_eq!((s.place, s.of), (1, 2));
    }

    #[tokio::test]
    async fn a_real_queue_counts_after_a_play_and_a_removal_in_round_robin() {
        real_queue_summaries(crack_music::music::play_order::PlayMode::RoundRobin).await;
    }

    #[tokio::test]
    async fn a_real_queue_counts_after_a_play_and_a_removal_in_linear_mode() {
        real_queue_summaries(crack_music::music::play_order::PlayMode::Linear).await;
    }

    fn field<'a>(card: &'a Card, name: &str) -> Option<&'a str> {
        card.fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.value.as_str())
    }

    /// `n` people with one current track of their own and `n` upcoming ones.
    fn crowd(n: u64, title: &str) -> (Vec<QueueEntry>, Vec<BlockView>) {
        let entries: Vec<_> = (0..=n)
            .map(|i| entry(title, who(100 + i), Some(60)))
            .collect();
        let blocks = entries
            .iter()
            .map(|e| block(e.requester.unwrap(), 0, &[e]))
            .collect();
        (entries, blocks)
    }

    #[test]
    fn more_than_ten_people_ends_with_and_n_more() {
        let (entries, blocks) = crowd(13, "song");
        let card = create_collapsed_queue_embed(&entries, &blocks, Duration::ZERO);
        let turns = field(&card, QUEUE_TURN_ORDER).unwrap();
        assert_eq!(turns.lines().count(), 11, "{turns}");
        assert!(turns.starts_with("1. <@101>  01/01  song"), "{turns}");
        assert!(turns.contains("10. <@110>"), "{turns}");
        assert!(!turns.contains("11. "), "{turns}");
        assert_eq!(turns.lines().last(), Some("and 3 more"));
    }

    #[test]
    fn exactly_ten_people_have_no_more_line() {
        let (entries, blocks) = crowd(10, "song");
        let card = create_collapsed_queue_embed(&entries, &blocks, Duration::ZERO);
        let turns = field(&card, QUEUE_TURN_ORDER).unwrap();
        assert_eq!(turns.lines().count(), 10);
        assert!(!turns.contains("more"));
    }

    #[test]
    fn long_titles_stay_within_the_field_limit() {
        let title = "*_[".repeat(200);
        let (entries, blocks) = crowd(12, &title);
        let card = create_collapsed_queue_embed(&entries, &blocks, Duration::ZERO);
        for f in &card.fields {
            assert!(
                f.value.chars().count() <= FIELD_MAX,
                "{}: {}",
                f.name,
                f.value
            );
        }
        let turns = field(&card, QUEUE_TURN_ORDER).unwrap();
        assert_eq!(turns.lines().count(), 11);
    }

    #[test]
    fn autoplay_is_named_autoplay() {
        let a1 = entry("a1", who(A), Some(10));
        let auto = entry("tune", Requester::Auto, Some(10));
        let blocks = [
            block(who(A), 0, &[&a1]),
            block(Requester::Auto, 0, &[&auto]),
        ];
        let card = create_collapsed_queue_embed(&[a1, auto], &blocks, Duration::ZERO);
        let turns = field(&card, QUEUE_TURN_ORDER).unwrap();
        assert!(turns.starts_with("1. Autoplay  01/01  tune"), "{turns}");
    }

    #[test]
    fn a_loading_next_track_shows_loading() {
        let a1 = entry("a1", who(A), Some(10));
        let b1 = pending(who(B));
        let blocks = [block(who(A), 0, &[&a1]), block(who(B), 0, &[&b1])];
        let card = create_collapsed_queue_embed(&[a1, b1], &blocks, Duration::ZERO);
        assert!(field(&card, QUEUE_TURN_ORDER)
            .unwrap()
            .ends_with("loading…"));
        assert!(card.footer.unwrap().text.contains("at least"));
    }

    #[test]
    fn the_card_shows_now_playing_up_next_and_the_footer() {
        let a1 = entry("a1", who(A), Some(225));
        let b1 = entry("b1", who(B), Some(60));
        let blocks = [block(who(A), 0, &[&a1]), block(who(B), 0, &[&b1])];
        let card = create_collapsed_queue_embed(&[a1, b1], &blocks, secs(130));
        assert_eq!(
            field(&card, QUEUE_NOW_PLAYING),
            Some("**a1** • 2:10 / 3:45 • <@11>")
        );
        assert_eq!(
            field(&card, QUEUE_UP_NEXT),
            Some("1. **b1** • 1:00 • <@22>")
        );
        assert_eq!(
            card.footer.unwrap().text,
            "Track 1 of 2 • 4:45 total • 2:35 remaining"
        );
    }

    #[test]
    fn now_playing_ends_with_its_requester() {
        let a1 = entry("a1", who(A), Some(225));
        let card = create_collapsed_queue_embed(&[a1], &[], secs(130));
        assert_eq!(
            field(&card, QUEUE_NOW_PLAYING),
            Some("**a1** • 2:10 / 3:45 • <@11>")
        );
        let auto = entry("tune", Requester::Auto, Some(60));
        let card = create_collapsed_queue_embed(&[auto], &[], Duration::ZERO);
        assert!(field(&card, QUEUE_NOW_PLAYING)
            .unwrap()
            .ends_with(" • Autoplay"));
    }

    #[test]
    fn a_long_title_still_leaves_room_for_the_requester() {
        let a1 = entry(&"x".repeat(400), who(A), Some(225));
        let card = create_collapsed_queue_embed(&[a1], &[], Duration::ZERO);
        let text = field(&card, QUEUE_NOW_PLAYING).unwrap();
        assert!(
            text.chars().count() <= FIELD_MAX,
            "{}",
            text.chars().count()
        );
        assert!(text.ends_with(" • <@11>"));
    }

    #[test]
    fn one_track_and_nothing_upcoming_has_only_now_playing_and_the_footer() {
        let a1 = entry("a1", who(A), Some(200));
        let blocks = [block(who(A), 0, &[&a1])];
        let card = create_collapsed_queue_embed(&[a1], &blocks, secs(50));
        assert!(field(&card, QUEUE_NOW_PLAYING).is_some());
        assert!(field(&card, QUEUE_UP_NEXT).is_none());
        assert!(field(&card, QUEUE_TURN_ORDER).is_none());
        assert_eq!(
            card.footer.unwrap().text,
            "Track 1 of 1 • 3:20 total • 2:30 remaining"
        );
    }

    #[test]
    fn an_empty_queue_says_nothing_is_playing() {
        let card = create_collapsed_queue_embed(&[], &[], Duration::ZERO);
        assert_eq!(
            field(&card, QUEUE_NOW_PLAYING),
            Some(QUEUE_NOTHING_IS_PLAYING)
        );
        assert!(card.fields.iter().all(|f| f.name != QUEUE_TURN_ORDER));
        assert!(card.footer.is_none());
    }

    fn buttons(rows: &[Row]) -> Vec<crack_model::Button> {
        match rows {
            [Row::Buttons(b)] => b.clone(),
            other => panic!("one row of buttons expected: {other:?}"),
        }
    }

    #[test]
    fn the_full_form_has_paging_and_a_collapse_button() {
        let b = buttons(&create_queue_btns(QueueForm::Full, 0, 3));
        let ids: Vec<_> = b.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(
            ids,
            ["q:first", "q:prev:0", "q:next:1", "q:last", "q:collapse:0"]
        );
        assert_eq!(b[4].label.as_deref(), Some("Collapse"));
        assert!(!b[4].disabled);
        // Labels, styles and disabled states are the plain navigation row's.
        let plain = buttons(&crate::messaging::interface::create_nav_btns(0, 3));
        for (mine, theirs) in b[..4].iter().zip(&plain) {
            assert_eq!(
                (&mine.label, &mine.style, mine.disabled),
                (&theirs.label, &theirs.style, theirs.disabled)
            );
        }
    }

    #[test]
    fn the_collapsed_form_has_only_expand() {
        let b = buttons(&create_queue_btns(QueueForm::Collapsed, 2, 3));
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].id, "q:expand:2");
        assert_eq!(b[0].label.as_deref(), Some("Expand"));
    }
}
