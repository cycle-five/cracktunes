//! Long random runs of every operation by several people in several servers,
//! with a model beside them that knows only song names, how far into each song
//! it is, and what each step means. After every step the lists and shelves must
//! be what the model says.
//!
//! In half the runs people's songs go in through the door only, and then each
//! one that waits is in the server where its owner's slot is active.
//!
//! The model takes the order songs play in from the queue itself, which is the
//! queue's business; which songs are where, and whose, is its own.

use super::{actor, lease, link, upload, Flaky};
use crate::{
    music::{
        audit::{Actor, BotReason},
        disconnect::disconnect,
        door::{self, Brought},
        guild_queue::{Place, Reservation},
        held::held_of,
        lookup::{Backend, Found, Lookup, LookupError, Via},
        moves::{load, move_to, park_from_server_as, reclaim, save, Moved},
        ops::{self, test_support::*, Filled, OpRefused, Target},
        play_order::PlayMode,
        player::PlaySource,
        policy::{self, Playing, Rules, Sticky},
        queue::{self, new_track, PutDown},
        resolver::Resolver,
        shelf::{NotParked, SlotGuard, Slots, SwitchRefused, Whereabouts},
        turn::Turn,
        view::{QueueEntry, Requester, Standing},
        MusicData, PlaybackOwner,
    },
    saved_song::SavedSong,
};
use crack_common::{
    errors::CrackedError,
    messages::{SHELF_NOTHING_ACTIVE, SHELF_NOTHING_PARKED, SHELF_SLOT_BUSY},
};
use crack_types::QueryType;
use rand::{rngs::StdRng, RngExt, SeedableRng};
use serenity::all::{ChannelId, GuildId, UserId};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

const RUNS: u64 = 300;
const STEPS: usize = 60;
const GUILDS: usize = 3;
const PEOPLE: usize = 3;

/// Every kind of step the runs must have made.
const EXERCISED: &[&str] = &[
    "play: ready",
    "play: loading",
    "play: upload",
    "play: paid",
    "play: autoplay",
    "play: list",
    "play: starts a queue",
    "play: outside the slot",
    "door: added",
    "door: loading",
    "door: started",
    "door: moved",
    "door: moved a loading song",
    "door: used up",
    "start: the empty queue",
    "door: add failed",
    "door: add failed after a move",
    "background: filled",
    "background: not found",
    "make room: dropped",
    "make room: nothing",
    "bring: next queue",
    "door: game",
    "bring: songs",
    "bring: already here",
    "bring: nothing",
    "bring: game",
    "fill: moved",
    "fill: queued",
    "fill: gone",
    "fill: game",
    "fail",
    "finish",
    "skip",
    "skip: several",
    "skip: nothing",
    "remove",
    "remove: locked",
    "move",
    "move: into another's block",
    "move: locked",
    "shuffle",
    "shuffle: around a lock",
    "save: lifted",
    "save: loose image",
    "save: locked image",
    "save: used up",
    "save: something stayed",
    "save: nothing active",
    "save: game",
    "load",
    "load: ended an image",
    "load: busy",
    "load: nothing parked",
    "load: game",
    "move_to",
    "move_to: from parked",
    "move_to: already there",
    "move_to: used up",
    "move_to: game",
    "reclaim",
    "reclaim: nothing",
    "reclaim: game",
    "create",
    "rename",
    "destroy",
    "switch",
    "switch: busy",
    "switch: unknown",
    "add",
    "add: not parked",
    "shelf remove",
    "shelf remove: not parked",
    "used_up",
    "fell off",
    "a write failed",
    "flush wrote",
    "game on",
    "game off",
    "a person in two servers",
    "clear",
    "clear: saved",
    "clear: nothing to clear",
    "clear: game",
    "stop",
    "stop: saved",
    "stop: nothing playing",
    "stop: game",
    "leave",
    "leave: saved",
    "leave: destroyed",
    "kick",
    "kick: saved",
    "kick: during a game",
    "seek",
    "two minutes",
    "two minutes: finishing",
    "finishing: ended",
    "finishing: fetched",
    "finishing: back here",
    "finishing: saved by an emptied room",
    "moved the playing song",
    "moved a paused song",
    "moved a repeating song near its end",
    "a paused room started the next",
    "pause",
    "pause: nothing playing",
    "resume",
    "repeat",
    "image: reclaimed",
];

/// How long every song is, in seconds.
const LENGTH: u64 = 200;

/// Where a song `at` seconds in picks up elsewhere; `None`: it is as good as
/// over, which a song on repeat never is. So no move takes it back more than
/// 3 s, or than the 5 s within which it starts again.
fn resume(at: u64, repeating: bool) -> Option<u64> {
    if at < 5 {
        Some(0)
    } else if LENGTH - at < 10 {
        repeating.then_some(0)
    } else {
        Some(at - 3)
    }
}

fn song_meta(name: &str) -> songbird::input::AuxMetadata {
    songbird::input::AuxMetadata {
        duration: Some(Duration::from_secs(LENGTH)),
        ..titled(name)
    }
}

fn secs_of(at: Option<Duration>) -> u64 {
    at.unwrap_or_default().as_secs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Own,
    Paid,
    Image { locked: bool },
    Autoplay,
}

impl Kind {
    fn standing(self) -> Standing {
        match self {
            Self::Own => Standing::Own,
            Self::Paid => Standing::Bought,
            Self::Image { locked } => Standing::Image { locked },
            Self::Autoplay => Standing::House,
        }
    }
}

/// A song in a server.
#[derive(Debug, Clone)]
struct Song {
    name: String,
    /// `None`: autoplay's.
    owner: Option<usize>,
    kind: Kind,
    /// The place it holds while it is looked up.
    place: Option<Uuid>,
    /// Whether it has a link that lasts. A loading one will not be an upload.
    lasting: bool,
    /// How far into it it is, when playing; else where it is to start.
    at: u64,
}

#[derive(Debug, Default)]
struct Server {
    playing: Option<Song>,
    waiting: Vec<Song>,
    /// What plays is paused, and is on repeat.
    paused: bool,
    repeating: bool,
    /// The next song to start starts paused.
    armed: bool,
}

impl Server {
    /// The playing song is taken away: a paused room stays paused.
    fn take_playing(&mut self) {
        self.armed |= self.paused;
        self.playing = None;
    }

    fn songs(&self) -> impl Iterator<Item = &Song> {
        self.playing.iter().chain(&self.waiting)
    }

    fn songs_mut(&mut self) -> impl Iterator<Item = &mut Song> {
        self.playing.iter_mut().chain(&mut self.waiting)
    }

    /// An image's song that is playing stays when the image is ended or moved,
    /// so a name may be playing and waiting at once.
    fn take_waiting(&mut self, name: &str) -> Song {
        let at = self.waiting.iter().position(|s| s.name == name);
        self.waiting.remove(at.expect("the model has it"))
    }
}

/// A song on a shelf: its name, and whether it was kept with its link.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    name: String,
    linked: bool,
    at: u64,
}

#[derive(Debug, Clone)]
struct Queue {
    id: Uuid,
    name: Option<String>,
    songs: Vec<Kept>,
    active: Option<usize>,
    /// While active: the songs it took to get there.
    last: Vec<Kept>,
    /// The server and name of the song it left playing to finish.
    finishing: Option<(usize, String)>,
}

/// What a load put into a server.
#[derive(Default)]
struct Loaded {
    /// How many songs are the owner's there for it.
    count: usize,
    /// How many of those were playing there already.
    kept: usize,
    places: Vec<(Kept, Option<Uuid>)>,
}

/// One person with an active queue in an emptied server: what a save takes, and
/// what it leaves playing.
type Leaving = (usize, Vec<Kept>, Option<String>);

/// The song the queue in front was finishing is no longer its: with nothing
/// else in it, it is used up.
fn forget_finishing(queues: &mut Vec<Queue>) {
    let Some(front) = queues.first_mut() else {
        return;
    };
    if front.finishing.take().is_some() && front.songs.is_empty() {
        queues.remove(0);
    }
}

/// The songs that are never found when the door looks them up.
fn unfindable(name: &str) -> bool {
    name[1..].parse::<usize>().is_ok_and(|n| n % 5 == 0)
}

/// Answers what the door looks up, once the run lets it: a step's own checks
/// are made with those places still loading.
struct Gated(watch::Receiver<bool>);

#[serenity::async_trait]
impl Backend for Gated {
    async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError> {
        let _ = self.0.clone().wait_for(|open| *open).await;
        let name = words(&lookup.query);
        if unfindable(&name) {
            return Err(LookupError::Failed(CrackedError::Other("not found")));
        }
        Ok(Found {
            source: PlaySource::url(link(&name)),
            metadata: Some(song_meta(&name)),
            via: Via::Link,
        })
    }
}

/// Prints how a run got where it failed.
struct Trace {
    seed: u64,
    steps: Vec<String>,
}

impl Drop for Trace {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("seed {}:\n  {}", self.seed, self.steps.join("\n  "));
        }
    }
}

struct World {
    data: MusicData,
    store: Arc<Flaky>,
    rng: StdRng,
    mode: PlayMode,
    limit: usize,
    /// People's songs go in through the door only.
    door: bool,
    /// Places lifted out while they were being looked up.
    lifted: BTreeSet<Uuid>,
    /// Lets the door's lookups be answered.
    gate: watch::Sender<bool>,
    /// Places the door is looking up: the entry, where and what.
    background: Vec<(Uuid, usize, String)>,
    servers: [Server; GUILDS],
    shelves: [Vec<Queue>; PEOPLE],
    game: [bool; GUILDS],
    /// The name of every entry seen.
    names: HashMap<Uuid, String>,
    /// Lookups under way: the place, what was asked, whose it is and where.
    lookups: Vec<(Reservation, String, usize, usize)>,
    /// Every song made, and those the steps have since done away with.
    made: BTreeSet<String>,
    gone: BTreeSet<String>,
    trace: Trace,
    counts: BTreeMap<&'static str, usize>,
}

fn guild(g: usize) -> GuildId {
    GuildId::new(g as u64 + 1)
}

fn user(p: usize) -> UserId {
    UserId::new((p as u64 + 1) * 100)
}

/// A track of autoplay's.
fn ready(name: &str, url: String) -> queue::QueuedTrack {
    new_track(PlaySource::url(url), Some(song_meta(name)), None)
}

fn words(query: &QueryType) -> String {
    match query {
        QueryType::Keywords(words) => words.clone(),
        QueryType::NewYoutubeDl((_, meta)) => meta.title.clone().expect("titled"),
        other => panic!("a query the run never made: {other:?}"),
    }
}

fn is_game(refused: &CrackedError) -> bool {
    matches!(refused, CrackedError::GameInProgress)
}

impl World {
    fn new(seed: u64) -> Self {
        let limit = 2 + usize::from(seed & 2 != 0);
        let store = Arc::new(Flaky::default());
        let sticky = if seed & 8 == 0 {
            Sticky::Always
        } else {
            Sticky::Off
        };
        let (gate, open) = watch::channel(false);
        let data = MusicData {
            slots: Slots::new(store.clone(), limit),
            rules: Rules {
                limit,
                sticky,
                ..Rules::default()
            },
            resolver: Resolver::new(1000, Arc::new(Gated(open))),
            ..test_music_data_in(ChannelId::new(5))
        };
        let mode = if seed & 1 == 0 {
            PlayMode::Linear
        } else {
            PlayMode::RoundRobin
        };
        for g in 0..GUILDS {
            let queue = data.queues.get(guild(g));
            queue.set_mode(mode);
            queue.seed_shuffles(seed * 16 + g as u64);
        }
        Self {
            data,
            mode,
            store,
            rng: StdRng::seed_from_u64(seed),
            limit,
            door: seed & 4 != 0,
            lifted: BTreeSet::new(),
            gate,
            background: Vec::new(),
            servers: Default::default(),
            shelves: Default::default(),
            game: [false; GUILDS],
            names: HashMap::new(),
            lookups: Vec::new(),
            made: BTreeSet::new(),
            gone: BTreeSet::new(),
            trace: Trace {
                seed,
                steps: Vec::new(),
            },
            counts: BTreeMap::new(),
        }
    }

    fn count(&mut self, what: &'static str) {
        *self.counts.entry(what).or_default() += 1;
    }

    fn note(&mut self, step: String) {
        self.trace.steps.push(step);
    }

    fn pick(&mut self, n: usize) -> usize {
        self.rng.random_range(0..n)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.pick(100) < percent
    }

    fn new_name(&mut self) -> String {
        let name = format!("s{}", self.made.len());
        self.made.insert(name.clone());
        name
    }

    fn entries(&self, g: usize) -> Vec<QueueEntry> {
        self.data.queues.get(guild(g)).entries()
    }

    fn name_of(&self, entry: &QueueEntry) -> String {
        match self.names.get(&entry.id) {
            Some(name) => name.clone(),
            None => entry.title().expect("a new entry has a title").to_owned(),
        }
    }

    /// The names in `g`'s list, in play order.
    fn order(&self, g: usize) -> Vec<String> {
        self.entries(g).iter().map(|e| self.name_of(e)).collect()
    }

    /// The names waiting in `g`, in play order: all but what plays.
    fn waiting_order(&self, g: usize) -> Vec<String> {
        let playing = usize::from(self.servers[g].playing.is_some());
        self.order(g).split_off(playing)
    }

    /// The song at play-order `at` of `g`.
    fn song_at(&self, g: usize, at: usize) -> &Song {
        let server = &self.servers[g];
        match &server.playing {
            Some(song) if at == 0 => song,
            _ => {
                let name = &self.order(g)[at];
                let song = server.waiting.iter().find(|s| s.name == *name);
                song.expect("the model has it")
            },
        }
    }

    /// Do away with the song at play-order `at` of `g`, given the list as it
    /// was.
    fn drop_at(&mut self, g: usize, order: &[String], at: usize, was_playing: bool) {
        let server = &mut self.servers[g];
        if at == 0 && was_playing {
            server.playing = None;
        } else {
            server.take_waiting(&order[at]);
        }
        self.gone.insert(order[at].clone());
    }

    fn active(&self, p: usize) -> Option<usize> {
        self.shelves[p].first().and_then(|q| q.active)
    }

    /// Cut the shelf to the limit, as the queues at the back fall off.
    fn trim(&mut self, p: usize) {
        while self.shelves[p].len() > self.limit {
            let fallen = self.shelves[p].pop().expect("over the limit");
            self.gone.extend(fallen.songs.into_iter().map(|s| s.name));
            self.count("fell off");
        }
    }

    async fn open(&self, p: usize) -> SlotGuard {
        self.data.slots.open(user(p)).await.unwrap()
    }

    // ---- steps ----

    async fn play(&mut self) {
        let (p, g) = (self.pick(PEOPLE), self.pick(GUILDS));
        if self.game[g] {
            return;
        }
        let roll = self.pick(100);
        if roll < 10 {
            let name = self.new_name();
            self.note(format!("autoplay {name} in {g}"));
            let guard = lease(&self.data, guild(g)).await;
            let track = ready(&name, link(&name));
            let id = queue::enqueue_track_back(&guard, &turn(Requester::Auto), track)
                .await
                .id;
            self.names.insert(id, name.clone());
            self.servers[g].waiting.push(Song {
                name,
                owner: None,
                kind: Kind::Autoplay,
                place: None,
                lasting: true,
                at: 0,
            });
            self.count("play: autoplay");
            return;
        }
        let paid = roll < 20;
        if !paid && self.door {
            self.door_play(p, g).await;
            return;
        }
        if !paid {
            match self.active(p) {
                Some(there) if there != g => self.count("play: outside the slot"),
                None if self.chance(70) => self.start(p, g).await,
                _ => {},
            }
        }
        let list = self.chance(10);
        let songs = if list { 3 } else { 1 };
        let form = self.pick(100);
        let guard = lease(&self.data, guild(g)).await;
        let added_on = if paid {
            Turn::bought(user(p))
        } else {
            turn(Requester::User(user(p)))
        };
        for _ in 0..songs {
            let name = self.new_name();
            let kind = if paid { Kind::Paid } else { Kind::Own };
            let mut place = None;
            let mut lasting = true;
            let id = if form < 35 {
                let held = held_of(&QueryType::Keywords(name.clone()));
                let at = if self.chance(20) {
                    Place::Next
                } else {
                    Place::Back
                };
                let reservation = ops::reserve(&guard, &added_on, held, at).await;
                let id = reservation.id();
                place = Some(id);
                self.lookups.push((reservation, name.clone(), p, g));
                self.count("play: loading");
                id
            } else {
                lasting = form < 85;
                let url = if lasting { link(&name) } else { upload(&name) };
                let track = new_track(PlaySource::url(url), Some(song_meta(&name)), Some(user(p)));
                self.count(if lasting {
                    "play: ready"
                } else {
                    "play: upload"
                });
                queue::enqueue_track_back(&guard, &added_on, track).await.id
            };
            if paid {
                self.count("play: paid");
            }
            if list {
                self.count("play: list");
            }
            self.note(format!(
                "{p} plays {name} in {g} ({kind:?}, loading {}, lasting {lasting})",
                place.is_some()
            ));
            self.names.insert(id, name.clone());
            self.servers[g].waiting.push(Song {
                name,
                owner: Some(p),
                kind,
                place,
                lasting,
                at: 0,
            });
        }
    }

    /// Whether a song of `p`'s own waits, loads or plays in `g`.
    fn has_own(&self, p: usize, g: usize) -> bool {
        let mut songs = self.servers[g].songs();
        songs.any(|s| s.owner == Some(p) && s.kind == Kind::Own)
    }

    /// Where the slot is active once the door has settled it, and whether
    /// that retires the queue.
    fn settled_slot(&self, p: usize) -> (Option<usize>, bool) {
        match self.active(p) {
            Some(g) if !self.has_own(p, g) => (None, true),
            active => (active, false),
        }
    }

    /// The songs last known of `p`'s active queue are those a move would take.
    fn refresh_last(&mut self, p: usize, g: usize) {
        self.check_servers();
        self.shelves[p][0].last = self.to_take(p, g, true).0;
    }

    /// Whether a song of `p`'s own is ready or playing in `g`.
    fn has_ready(&self, p: usize, g: usize) -> bool {
        self.servers[g]
            .songs()
            .any(|s| s.owner == Some(p) && s.kind == Kind::Own && s.place.is_none())
    }

    async fn make_room(&mut self, p: usize) {
        let (active, used_up) = self.settled_slot(p);
        self.break_store(0);
        let fell = door::make_room(&self.data, user(p)).await;
        self.written().await;
        self.note(format!("room is made for {p}"));
        if used_up {
            self.shelves[p].remove(0);
        }
        let mut expected = Vec::new();
        if let Some(g) = active {
            self.refresh_last(p, g);
            if self.has_ready(p, g) {
                expected = self.shelves[p]
                    .iter()
                    .skip(self.limit)
                    .map(|q| q.id)
                    .collect();
                self.trim(p);
                assert!(self.shelves[p].len() <= self.limit);
            }
        }
        let fell: Vec<Uuid> = fell.iter().map(|q| q.id).collect();
        assert_eq!(fell, expected);
        self.count(if fell.is_empty() {
            "make room: nothing"
        } else {
            "make room: dropped"
        });
    }

    /// Let the door's lookups answer, and do to the model what each does.
    async fn answer_background(&mut self) {
        if self.background.is_empty() {
            return;
        }
        self.gate.send_replace(true);
        let pending = |world: &Self| {
            world
                .background
                .iter()
                .any(|(id, g, _)| world.data.queues.get(guild(*g)).is_pending(*id))
        };
        for _ in 0..1000 {
            if !pending(self) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!pending(self), "a moved place is still loading");
        self.gate.send_replace(false);
        for (id, g, name) in std::mem::take(&mut self.background) {
            let there = self.servers[g].songs().any(|s| s.place == Some(id));
            if !there {
                continue;
            }
            if unfindable(&name) {
                self.servers[g].waiting.retain(|s| s.place != Some(id));
                self.gone.insert(name);
                self.count("background: not found");
            } else {
                let song = self.servers[g].songs_mut().find(|s| s.place == Some(id));
                song.expect("checked").place = None;
                self.count("background: filled");
            }
        }
    }

    /// The places that arrived in `g` are the door's to look up.
    fn looked_up(&mut self, g: usize, songs: &[(Kept, Option<Uuid>)]) {
        let places = songs
            .iter()
            .filter_map(|(song, place)| Some(((*place)?, g, song.name.clone())));
        self.background.extend(places);
    }

    /// Songs asked for, through the door.
    async fn door_play(&mut self, p: usize, g: usize) {
        let name = self.new_name();
        let form = self.pick(100);
        let loading = form < 35;
        let lasting = form < 85;
        let at = if loading && self.chance(20) {
            Place::Next
        } else {
            Place::Back
        };
        self.note(format!(
            "{p} adds {name} in {g} through the door (loading {loading}, lasting {lasting})"
        ));
        let (active, used_up) = self.settled_slot(p);
        let from = active.filter(|&from| from != g);
        let to_take = from.map(|from| (from, self.to_take(p, from, true)));
        let before = self.stored();
        let url = if lasting { link(&name) } else { upload(&name) };
        let asked = name.clone();
        let broken = self.chance(8);
        self.break_store(0);
        let added = door::adding(
            &self.data,
            user(p),
            guild(g),
            actor(),
            async move |guard, turn| {
                if broken {
                    return Err(CrackedError::Other("the add failed"));
                }
                if loading {
                    let held = held_of(&QueryType::Keywords(asked));
                    let place = ops::reserve(guard, turn, held, at).await;
                    Ok((place.id(), Some(place)))
                } else {
                    // The track says somebody else asked.
                    let track =
                        new_track(PlaySource::url(url), Some(song_meta(&asked)), Some(user(9)));
                    let entry = queue::enqueue_track_back(guard, turn, track).await;
                    Ok((entry.id, None))
                }
            },
        )
        .await;
        self.written().await;
        if self.game[g] || from.is_some_and(|from| self.game[from]) {
            assert!(is_game(&added.expect_err("a game")));
            self.gone.insert(name);
            self.count("door: game");
            return;
        }
        if broken {
            assert_eq!(added.expect_err("broken").to_string(), "the add failed");
            self.gone.insert(name);
            self.count("door: add failed");
            // The move stands, and nothing else does.
            if let Some((from, (taken, _, _))) = to_take {
                let brought = !taken.is_empty();
                let image = policy::image(&self.data.rules);
                self.saved(p, from, taken, None, image);
                if brought {
                    let places = self.load_into(p, g, &before, None).places;
                    self.looked_up(g, &places);
                }
                self.count("door: add failed after a move");
            }
            self.answer_background().await;
            return;
        }
        let entered = added.expect("added");
        let (id, place) = entered.value;
        if at == Place::Back {
            self.check_places(&before);
        }
        if used_up {
            self.shelves[p].remove(0);
            self.count("door: used up");
        }
        let (mut brought, mut stayed) = (0, 0);
        if let Some((from, (taken, left, _))) = to_take {
            stayed = left;
            let any = !taken.is_empty();
            if taken.iter().any(|song| !song.linked) {
                self.count("door: moved a loading song");
            }
            let image = policy::image(&self.data.rules);
            self.saved(p, from, taken, None, image);
            if any {
                let loaded = self.load_into(p, g, &before, Some(id));
                brought = loaded.count;
                self.looked_up(g, &loaded.places);
                self.count("door: moved");
            }
        }
        assert_eq!((entered.brought, entered.stayed), (brought, stayed));
        if self.active(p) != Some(g) {
            let made = self.open(p).await.slot().expect("started").id;
            self.started(p, g, made);
            self.count("door: started");
        }
        self.names.insert(id, name.clone());
        self.servers[g].waiting.push(Song {
            name: name.clone(),
            owner: Some(p),
            kind: Kind::Own,
            place: place.as_ref().map(Reservation::id),
            lasting,
            at: 0,
        });
        if let Some(place) = place {
            self.lookups.push((place, name, p, g));
            self.count("door: loading");
        }
        self.refresh_last(p, g);
        self.count("door: added");
        self.answer_background().await;
        if self.chance(80) {
            self.make_room(p).await;
        }
    }

    /// An empty `/play`.
    async fn bring_step(&mut self) {
        let (p, g) = (self.pick(PEOPLE), self.pick(GUILDS));
        let (active, used_up) = self.settled_slot(p);
        let from = active.filter(|&from| from != g);
        let to_take = from.map(|from| (from, self.to_take(p, from, true)));
        let before = self.stored();
        self.break_store(0);
        let brought = door::bring(&self.data, user(p), guild(g), actor()).await;
        self.written().await;
        self.check_places(&before);
        self.note(format!("{p} brings their queue to {g}"));
        if self.game[g] || from.is_some_and(|from| self.game[from]) {
            assert!(is_game(&brought.expect_err("a game")));
            self.count("bring: game");
            return;
        }
        let finishing_in_game = self.finishing_in_game(p, g);
        if finishing_in_game {
            assert!(is_game(&brought.expect_err("a game where it finishes")));
            self.count("bring: game");
            return;
        }
        let brought = brought.expect("brought");
        if used_up {
            self.shelves[p].remove(0);
        }
        if active == Some(g) {
            assert_eq!(brought, Brought::AlreadyHere);
            self.refresh_last(p, g);
            self.count("bring: already here");
            return;
        }
        let mut stayed = 0;
        let mut used = false;
        // An empty queue was put in front of one with songs.
        let behind = self.shelves[p].iter().skip(1).any(|q| !q.songs.is_empty());
        let empty_in_front = to_take.is_none() && behind && !self.has_parked_songs(p);
        if let Some((from, (taken, left, _))) = to_take {
            stayed = left;
            used = taken.is_empty();
            let image = policy::image(&self.data.rules);
            self.saved(p, from, taken, None, image);
        }
        // What the slot holds now is loaded; and when that was only a song
        // that has ended, the queue behind it.
        let mut count = 0;
        for _ in 0..2 {
            if count > 0 || !self.has_parked_songs(p) {
                break;
            }
            let loaded = self.load_into(p, g, &before, None);
            self.looked_up(g, &loaded.places);
            count = loaded.count;
            if used {
                self.count("bring: next queue");
            }
            used = true;
        }
        if count == 0 && stayed == 0 {
            if empty_in_front {
                assert_eq!(brought, Brought::EmptyInFront);
            } else {
                assert_eq!(brought, Brought::Nothing);
            }
            self.count("bring: nothing");
            return;
        }
        assert_eq!(brought, Brought::Songs { count, stayed });
        self.count("bring: songs");
        self.answer_background().await;
    }

    /// Let the writes the door leaves behind happen.
    async fn written(&mut self) {
        tokio::task::yield_now().await;
        self.store.disarm();
    }

    /// `p` starts the queue `made` in `g`: an empty one in the slot, or a new
    /// one in front.
    fn started(&mut self, p: usize, g: usize, made: Uuid) {
        let empty = self.shelves[p]
            .first()
            .is_some_and(|front| front.active.is_none() && front.songs.is_empty());
        if !empty {
            forget_finishing(&mut self.shelves[p]);
        }
        match self.shelves[p].first_mut() {
            Some(front) if empty => {
                assert_eq!(front.id, made, "an empty queue was not the one started");
                front.active = Some(g);
                front.last.clear();
                front.finishing = None;
                self.count("start: the empty queue");
            },
            _ => self.shelves[p].insert(
                0,
                Queue {
                    id: made,
                    name: None,
                    songs: Vec::new(),
                    active: Some(g),
                    last: Vec::new(),
                    finishing: None,
                },
            ),
        }
    }

    async fn start(&mut self, p: usize, g: usize) {
        let mut slot = self.open(p).await;
        let made = slot.start(None, guild(g)).unwrap();
        self.commit(&mut slot).await;
        self.started(p, g, made);
        self.count("play: starts a queue");
        self.note(format!("{p} starts a queue in {g}"));
    }

    /// Fail a write now and then: the one after `through` more.
    fn break_store(&mut self, through: usize) {
        if self.chance(20) {
            self.store.arm(through);
            self.note(format!("write {through} of this step fails"));
        }
    }

    async fn commit(&mut self, slot: &mut SlotGuard) {
        self.break_store(0);
        if !slot.commit().await {
            self.count("a write failed");
        }
        self.store.disarm();
    }

    /// With a working store, everything is written and the rows are what
    /// memory holds.
    async fn flush(&mut self) {
        let mut stale = false;
        for p in 0..PEOPLE {
            let memory = self.open(p).await.stored();
            stale |= self.store.inner.stored(user(p)) != memory;
        }
        assert_eq!(self.data.slots.flush().await, 0);
        for p in 0..PEOPLE {
            let memory = self.open(p).await.stored();
            assert_eq!(self.store.inner.stored(user(p)), memory, "{p}'s rows");
        }
        if stale {
            self.count("flush wrote");
        }
    }

    async fn look_up(&mut self) {
        if self.lookups.is_empty() {
            return;
        }
        let at = self.pick(self.lookups.len());
        let (reservation, name, p, g) = self.lookups.swap_remove(at);
        let id = reservation.id();
        let there = self.servers[g].songs().any(|s| s.place == Some(id));
        if self.chance(25) {
            self.note(format!("the lookup of {name} in {g} fails"));
            ops::fail(reservation).await;
            if there {
                self.servers[g].waiting.retain(|s| s.place != Some(id));
                self.gone.insert(name);
                self.count("fail");
            }
            return;
        }
        self.note(format!("the lookup of {name} in {g} answers"));
        let track = new_track(
            PlaySource::url(link(&name)),
            Some(song_meta(&name)),
            Some(user(p)),
        );
        let filled = ops::fill(&self.data, actor(), reservation, track)
            .await
            .unwrap();
        match filled {
            Filled::Queued(_) => {
                assert!(there, "{name} was queued in a place that had gone");
                let song = self.servers[g].songs_mut().find(|s| s.place == Some(id));
                song.expect("checked").place = None;
                self.count("fill: queued");
            },
            Filled::Gone => {
                assert!(!there, "{name}'s place was lost");
                assert!(!self.lifted.contains(&id), "{name} moved, not removed");
                self.count("fill: gone");
            },
            Filled::Moved => {
                assert!(!there, "{name}'s place was lost");
                assert!(self.lifted.contains(&id), "{name} was removed, not moved");
                self.count("fill: moved");
            },
            Filled::GameInProgress => {
                assert!(self.game[g]);
                if there {
                    self.servers[g].waiting.retain(|s| s.place != Some(id));
                    self.gone.insert(name);
                }
                self.count("fill: game");
            },
        }
    }

    async fn finish(&mut self) {
        let g = self.pick(GUILDS);
        let Some(playing) = self.servers[g].playing.take() else {
            return;
        };
        self.note(format!("{} finishes in {g}", playing.name));
        let id = self.entries(g)[0].id;
        self.data
            .queues
            .fake_player(guild(g))
            .finish(id, Duration::from_secs(1));
        self.gone.insert(playing.name);
        self.count("finish");
    }

    async fn skip(&mut self) {
        let g = self.pick(GUILDS);
        if self.game[g] {
            return;
        }
        let many = if self.chance(20) { 3 } else { 1 };
        let order = self.order(g);
        let guard = lease(&self.data, guild(g)).await;
        let skipped = ops::skip_on(&guard, many, None).await;
        if self.servers[g].playing.is_none() {
            assert!(matches!(skipped, Err(OpRefused::NothingPlaying)));
            self.count("skip: nothing");
            return;
        }
        assert!(skipped.is_ok());
        self.note(format!("skip {many} in {g}"));
        for at in 0..many.min(order.len()) {
            self.drop_at(g, &order, at, true);
        }
        self.count(if many > 1 { "skip: several" } else { "skip" });
    }

    /// The servers with a locked song in them.
    fn locked_in(&self) -> Vec<usize> {
        let locked = |s: &Song| s.kind == (Kind::Image { locked: true });
        (0..GUILDS)
            .filter(|&g| self.servers[g].songs().any(locked))
            .collect()
    }

    async fn remove(&mut self) {
        // Often aimed at a locked song, which a pick at random seldom finds.
        let held = self.locked_in();
        let aimed = !held.is_empty() && self.chance(90);
        let g = if aimed {
            held[self.pick(held.len())]
        } else {
            self.pick(GUILDS)
        };
        let order = self.order(g);
        if self.game[g] || order.len() <= 1 {
            return;
        }
        let locked_at: Vec<usize> = (0..order.len())
            .filter(|&at| self.song_at(g, at).kind == (Kind::Image { locked: true }))
            .collect();
        let at = match locked_at.first() {
            Some(&at) if aimed => at,
            _ => self.pick(order.len()),
        };
        let locked = self.song_at(g, at).kind == (Kind::Image { locked: true });
        let was_playing = self.servers[g].playing.is_some();
        let guard = lease(&self.data, guild(g)).await;
        let removed = ops::remove_on(&guard, Target::Index(at)).await;
        self.note(format!("remove {} from {g}", order[at]));
        if locked {
            assert!(matches!(removed, Err(OpRefused::Locked { .. })));
            self.count("remove: locked");
            return;
        }
        assert!(removed.is_ok());
        self.drop_at(g, &order, at, was_playing);
        self.count("remove");
    }

    async fn drag(&mut self) {
        let g = self.pick(GUILDS);
        let order = self.order(g);
        if self.game[g] || order.len() <= 2 {
            return;
        }
        let at = 1 + self.pick(order.len() - 1);
        let to = 1 + self.pick(order.len() - 1);
        let locked = self.song_at(g, at).kind == (Kind::Image { locked: true });
        let id = self.entries(g)[at].id;
        let guard = lease(&self.data, guild(g)).await;
        let moved = ops::move_on(&guard, Target::Index(at), to).await;
        self.note(format!("move {} to {to} in {g}", order[at]));
        if locked {
            assert!(matches!(moved, Err(OpRefused::Locked { .. })));
            self.count("move: locked");
            return;
        }
        assert!(moved.is_ok());
        self.count("move");
        let queue = self.data.queues.get(guild(g));
        let block = queue.block_of(id);
        let owner = queue
            .blocks()
            .iter()
            .find(|b| Some(b.id) == block)
            .map(|b| b.owner);
        let asked = queue
            .entries()
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.requester);
        if owner != asked {
            self.count("move: into another's block");
        }
    }

    async fn shuffle(&mut self) {
        let g = self.pick(GUILDS);
        if self.game[g] {
            return;
        }
        let locks = |entries: &[QueueEntry]| -> Vec<(usize, Uuid)> {
            entries
                .iter()
                .enumerate()
                .skip(1)
                .filter(|(_, e)| e.standing == (Standing::Image { locked: true }))
                .map(|(at, e)| (at, e.id))
                .collect()
        };
        let before = locks(&self.entries(g));
        let guard = lease(&self.data, guild(g)).await;
        assert!(ops::shuffle_on(&guard).await.is_ok());
        self.note(format!("shuffle {g}"));
        // A loading front is settled again, which may move everything up one.
        if self.entries(g).first().is_some_and(|e| !e.pending) {
            assert_eq!(locks(&self.entries(g)), before, "a locked song moved");
        }
        self.count("shuffle");
        if !before.is_empty() {
            self.count("shuffle: around a lock");
        }
    }

    /// What kind of playing song of `g` is about to be taken away.
    fn count_taken(&mut self, g: usize) {
        let server = &self.servers[g];
        let near = server
            .playing
            .as_ref()
            .is_some_and(|song| LENGTH - song.at < 10);
        let (paused, repeating) = (server.paused, server.repeating);
        if paused {
            self.count("moved a paused song");
        }
        if repeating && near {
            self.count("moved a repeating song near its end");
        }
    }

    /// The names a save of `p` from `g` takes, in play order, how many of
    /// theirs it leaves for want of a link, and the one it leaves playing to
    /// finish. `comes`: the playing song is taken.
    fn to_take(&self, p: usize, g: usize, comes: bool) -> (Vec<Kept>, usize, Option<String>) {
        let mut taken = Vec::new();
        let mut stayed = 0;
        let mut finishing = None;
        let playing = self.servers[g].playing.as_ref();
        if let Some(song) = playing.filter(|s| s.owner == Some(p) && s.kind == Kind::Own) {
            match (comes, song.lasting) {
                (true, true) => {
                    taken.extend(resume(song.at, self.servers[g].repeating).map(|at| Kept {
                        name: song.name.clone(),
                        linked: true,
                        at,
                    }))
                },
                (true, false) => stayed += 1,
                (false, true) => finishing = Some(song.name.clone()),
                (false, false) => {},
            }
        }
        for name in self.waiting_order(g) {
            let found = self.servers[g].waiting.iter().find(|s| s.name == name);
            let Some(song) = found else { continue };
            if song.owner != Some(p) || song.kind != Kind::Own {
                continue;
            }
            if song.lasting {
                taken.push(Kept {
                    linked: song.place.is_none(),
                    at: song.at,
                    name,
                });
            } else {
                stayed += 1;
            }
        }
        (taken, stayed, finishing)
    }

    /// What a save does when its commit goes through.
    fn saved(
        &mut self,
        p: usize,
        g: usize,
        taken: Vec<Kept>,
        finishing: Option<String>,
        image: Option<bool>,
    ) {
        // Theirs, it is the first taken. An image playing may share its name
        // with a song of the queue's that waits behind it.
        let playing = self.servers[g].playing.as_ref();
        let playing = playing.filter(|s| s.owner == Some(p) && s.kind == Kind::Own);
        let playing = playing.map(|s| s.name.clone());
        let took_playing = taken
            .first()
            .is_some_and(|k| Some(&k.name) == playing.as_ref());
        if took_playing {
            self.count("moved the playing song");
            self.count_taken(g);
        }
        match image {
            None => {
                for (at, song) in taken.iter().enumerate() {
                    if took_playing && at == 0 {
                        self.servers[g].take_playing();
                        continue;
                    }
                    let gone = self.servers[g].take_waiting(&song.name);
                    self.lifted.extend(gone.place);
                }
            },
            Some(locked) => {
                let image = Kind::Image { locked };
                for song in self.servers[g].songs_mut() {
                    let newly = taken.iter().any(|k| k.name == song.name)
                        || finishing.as_ref() == Some(&song.name);
                    let theirs = song.owner == Some(p);
                    if theirs && (newly || matches!(song.kind, Kind::Image { .. })) {
                        song.kind = image;
                    }
                }
            },
        }
        if taken.is_empty() && finishing.is_none() {
            self.shelves[p].remove(0);
        } else {
            self.shelves[p][0].songs = taken;
            self.shelves[p][0].active = None;
            self.shelves[p][0].finishing = finishing.map(|name| (g, name));
        }
    }

    /// Whether `p`'s queue would fetch a song from a server with a game to go
    /// to `g`.
    fn finishing_in_game(&self, p: usize, g: usize) -> bool {
        let finishing = self.shelves[p].first().and_then(|q| q.finishing.as_ref());
        finishing.is_some_and(|(from, _)| *from != g && self.game[*from])
    }

    /// The song `p`'s queue is finishing comes to the front of it, if it can
    /// still be had. A queue left with nothing is used up.
    fn fetch(&mut self, p: usize) -> bool {
        let Some((from, name)) = self.shelves[p][0].finishing.take() else {
            return false;
        };
        let playing = self.servers[from].playing.clone();
        let playing = playing.filter(|s| s.name == name);
        let repeating = self.servers[from].repeating;
        let came = playing.and_then(|song| Some((resume(song.at, repeating)?, song.kind)));
        if let Some((at, kind)) = came {
            let linked = true;
            self.shelves[p][0]
                .songs
                .insert(0, Kept { name, linked, at });
            if kind == Kind::Own {
                self.count_taken(from);
                self.servers[from].take_playing();
            }
            self.count("finishing: fetched");
        }
        if self.shelves[p][0].songs.is_empty() {
            self.shelves[p].remove(0);
        }
        came.is_some()
    }

    /// The parked queue in `p`'s slot goes into `g`.
    fn load_into(
        &mut self,
        p: usize,
        g: usize,
        before: &[Vec<QueueEntry>],
        then: Option<Uuid>,
    ) -> Loaded {
        let id = self.shelves[p][0].id;
        let elsewhere = self.shelves[p][0].finishing.as_ref();
        if elsewhere.is_some_and(|(from, _)| *from != g) {
            self.fetch(p);
            if self.shelves[p].first().is_none_or(|q| q.id != id) {
                return Loaded::default();
            }
        }
        let mut kept = 0;
        if self.shelves[p][0].finishing.take().is_some() {
            let song = self.servers[g].playing.as_mut().expect("it finishes here");
            song.kind = Kind::Own;
            kept = 1;
            self.count("finishing: back here");
        } else {
            let first = self.shelves[p][0].songs.first().filter(|s| s.linked);
            let first = first.map(|s| s.name.clone());
            let playing = self.servers[g].playing.as_mut();
            let image = playing.filter(|s| {
                s.owner == Some(p)
                    && matches!(s.kind, Kind::Image { .. })
                    && Some(&s.name) == first.as_ref()
            });
            if let Some(song) = image {
                song.kind = Kind::Own;
                self.shelves[p][0].songs.remove(0);
                kept = 1;
                self.count("image: reclaimed");
            }
        }
        let places = self.arrived(p, g, before, then);
        let count = places.len() + kept;
        self.put_in(p, g, places.clone());
        // With a song playing there already, the queue is told of at once.
        if kept > 0 {
            self.shelves[p][0].last = self.to_take(p, g, true).0;
        }
        Loaded {
            count,
            kept,
            places,
        }
    }

    fn image(&mut self) -> Option<bool> {
        match self.pick(4) {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    async fn save_step(&mut self) {
        let p = self.pick(PEOPLE);
        let image = self.image();
        let mut slot = self.open(p).await;
        // Read before the save changes the list.
        let to_take = self.active(p).map(|g| self.to_take(p, g, true));
        self.break_store(0);
        let before = self.stored();
        let saved = save(&self.data, &mut slot, actor(), image).await;
        self.store.disarm();
        for g in 0..GUILDS {
            self.data.queues.get(guild(g)).settled().await;
        }
        self.check_places(&before);
        if image.is_some() {
            assert_eq!(self.ids(&self.stored()), self.ids(&before), "a copy moved");
        }
        self.note(format!("{p} saves (image {image:?})"));
        let Some(g) = self.active(p) else {
            let error = saved.expect_err("nothing was active");
            assert_eq!(error.to_string(), SHELF_NOTHING_ACTIVE);
            self.count("save: nothing active");
            return;
        };
        if self.game[g] {
            assert!(is_game(&saved.expect_err("a game")));
            self.count("save: game");
            return;
        }
        let (taken, stayed, _) = to_take.expect("active");
        let songs = taken.len();
        let copied = image.is_some() && songs > 0;
        let moved = Moved {
            songs,
            stayed,
            copied,
        };
        assert_eq!(saved.expect("saved"), moved);
        self.count(match image {
            None => "save: lifted",
            Some(false) => "save: loose image",
            Some(true) => "save: locked image",
        });
        if songs == 0 {
            self.count("save: used up");
        }
        if stayed > 0 {
            self.count("save: something stayed");
        }
        self.saved(p, g, taken, None, image);
    }

    /// The slot of `p` arrives in `g`, given the lists as they were and the
    /// entry added after it, if any. The songs, with the place each holds.
    fn arrived(
        &mut self,
        p: usize,
        g: usize,
        before: &[Vec<QueueEntry>],
        then: Option<Uuid>,
    ) -> Vec<(Kept, Option<Uuid>)> {
        let images: Vec<String> = self.servers[g]
            .waiting
            .iter()
            .filter(|s| s.owner == Some(p) && matches!(s.kind, Kind::Image { .. }))
            .map(|s| s.name.clone())
            .collect();
        if !images.is_empty() {
            self.count("load: ended an image");
        }
        for name in images {
            // Its queue is coming back: a place of it moved, and was not
            // removed.
            let image = self.servers[g].take_waiting(&name);
            self.lifted.extend(image.place);
            self.gone.insert(name);
        }

        let songs = std::mem::take(&mut self.shelves[p][0].songs);
        self.shelves[p][0].active = Some(g);
        self.shelves[p][0].last.clone_from(&songs);
        // What is new in the list, in play order: they play in the order they
        // were kept in, and each is the song the model says.
        let added: Vec<QueueEntry> = self
            .entries(g)
            .into_iter()
            .filter(|e| before[g].iter().all(|b| b.id != e.id) && Some(e.id) != then)
            .collect();
        let titles: Vec<_> = added.iter().map(|e| e.title()).collect();
        let kept: Vec<_> = songs.iter().map(|s| Some(s.name.as_str())).collect();
        assert_eq!(titles, kept, "other songs, or out of order");
        songs
            .into_iter()
            .zip(added)
            .map(|(song, entry)| {
                self.names.insert(entry.id, song.name.clone());
                assert_eq!(entry.pending, !song.linked, "{}", song.name);
                assert_eq!(secs_of(entry.start_at), song.at, "{}", song.name);
                (song, entry.pending.then_some(entry.id))
            })
            .collect()
    }

    /// Put into the model's `g` the songs that arrived there.
    fn put_in(&mut self, p: usize, g: usize, songs: Vec<(Kept, Option<Uuid>)>) {
        for (song, place) in songs {
            self.servers[g].waiting.push(Song {
                owner: Some(p),
                kind: Kind::Own,
                place,
                lasting: true,
                at: song.at,
                name: song.name,
            });
        }
    }

    /// What a load does, given the lists as they were.
    fn loaded(&mut self, p: usize, g: usize, put: PutDown, before: &[Vec<QueueEntry>]) {
        let loaded = self.load_into(p, g, before, None);
        let songs = loaded.places;
        let loading = songs.iter().filter(|(_, place)| place.is_some()).count();
        assert_eq!(
            (put.ready, put.loading.len(), put.kept),
            (songs.len() - loading, loading, loaded.kept)
        );
        for (reservation, query) in put.loading {
            let name = words(&query);
            let held = songs.iter().find(|(song, _)| song.name == name);
            assert_eq!(held.expect("kept").1, Some(reservation.id()));
            self.lookups.push((reservation, name, p, g));
        }
    }

    fn has_parked_songs(&self, p: usize) -> bool {
        let front = self.shelves[p].first();
        front.is_some_and(|q| !q.songs.is_empty() || q.finishing.is_some())
    }

    async fn load_step(&mut self) {
        let (p, g) = (self.pick(PEOPLE), self.pick(GUILDS));
        let mut slot = self.open(p).await;
        self.break_store(0);
        let before = self.stored();
        let loaded = load(&self.data, &mut slot, actor(), guild(g)).await;
        self.store.disarm();
        self.check_places(&before);
        self.note(format!("{p} loads into {g}"));
        if self.active(p).is_some() {
            let error = loaded.expect_err("the slot was busy");
            assert_eq!(error.to_string(), SHELF_SLOT_BUSY);
            self.count("load: busy");
        } else if self.game[g] {
            assert!(is_game(&loaded.expect_err("a game")));
            self.count("load: game");
        } else if self.finishing_in_game(p, g) {
            assert!(is_game(&loaded.expect_err("a game where it finishes")));
            self.count("load: game");
        } else if !self.has_parked_songs(p) {
            let error = loaded.expect_err("nothing parked");
            assert_eq!(error.to_string(), SHELF_NOTHING_PARKED);
            self.count("load: nothing parked");
        } else {
            self.loaded(p, g, loaded.expect("loaded"), &before);
            self.count("load");
        }
    }

    async fn move_step(&mut self) {
        let (p, g) = (self.pick(PEOPLE), self.pick(GUILDS));
        let image = self.image();
        let mut slot = self.open(p).await;
        // Read before the move changes the list.
        let to_take = self.active(p).map(|from| self.to_take(p, from, true));
        // Either write of the move.
        let through = self.pick(2);
        self.break_store(through);
        let before = self.stored();
        let moved = move_to(&self.data, &mut slot, actor(), guild(g), image).await;
        self.store.disarm();
        self.check_places(&before);
        // A copy moves nothing where it was made.
        if let (Some(from), Some(_)) = (self.active(p), image) {
            if from != g {
                assert_eq!(self.ids(&self.stored())[from], self.ids(&before)[from]);
            }
        }
        self.note(format!("{p} moves to {g} (image {image:?})"));
        if self.game[g] {
            assert!(is_game(&moved.expect_err("a game there")));
            self.count("move_to: game");
            return;
        }
        let mut left = 0;
        match self.active(p) {
            Some(from) if from == g => {
                assert_eq!(moved.expect("nothing to do").put.ready, 0);
                self.count("move_to: already there");
                return;
            },
            Some(from) if self.game[from] => {
                assert!(is_game(&moved.expect_err("a game here")));
                self.count("move_to: game");
                return;
            },
            Some(from) => {
                let (taken, stayed, _) = to_take.expect("active");
                left = stayed;
                let used_up = taken.is_empty();
                self.saved(p, from, taken, None, image);
                if used_up {
                    let moved = moved.expect("used up");
                    assert_eq!((moved.put.ready, moved.stayed), (0, left));
                    self.count("move_to: used up");
                    return;
                }
            },
            None => self.count("move_to: from parked"),
        }
        if self.finishing_in_game(p, g) {
            assert!(is_game(&moved.expect_err("a game where it finishes")));
            self.count("move_to: game");
        } else if !self.has_parked_songs(p) {
            let error = moved.expect_err("nothing parked");
            assert_eq!(error.to_string(), SHELF_NOTHING_PARKED);
        } else {
            let moved = moved.expect("moved");
            assert!(moved.parked.is_none());
            assert_eq!(moved.stayed, left);
            self.loaded(p, g, moved.put, &before);
            self.count("move_to");
        }
    }

    async fn reclaim_step(&mut self) {
        // Often aimed at someone with an image to reclaim.
        let images: Vec<(usize, usize)> = (0..GUILDS)
            .flat_map(|g| {
                let waiting = self.servers[g].waiting.iter();
                waiting
                    .filter(|s| matches!(s.kind, Kind::Image { .. }))
                    .filter_map(move |s| s.owner.map(|p| (p, g)))
            })
            .collect();
        let (p, g) = if !images.is_empty() && self.chance(70) {
            images[self.pick(images.len())]
        } else {
            (self.pick(PEOPLE), self.pick(GUILDS))
        };
        let before = self.stored();
        let reclaimed = reclaim(&self.data, user(p), actor(), guild(g)).await;
        self.check_places(&before);
        self.note(format!("{p} reclaims in {g}"));
        if self.game[g] {
            assert!(is_game(&reclaimed.expect_err("a game")));
            self.count("reclaim: game");
            return;
        }
        let images: Vec<String> = self.servers[g]
            .waiting
            .iter()
            .filter(|s| s.owner == Some(p) && matches!(s.kind, Kind::Image { .. }))
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(reclaimed.expect("reclaimed"), images.len());
        self.count(if images.is_empty() {
            "reclaim: nothing"
        } else {
            "reclaim"
        });
        for name in images {
            self.servers[g].take_waiting(&name);
            self.gone.insert(name);
        }
    }

    /// One of the person's queues, or now and then an id that is none.
    fn some_queue(&mut self, p: usize) -> Uuid {
        let len = self.shelves[p].len();
        if len == 0 || self.chance(10) {
            return Uuid::new_v4();
        }
        let at = self.pick(len);
        self.shelves[p][at].id
    }

    async fn shelf_step(&mut self) {
        let p = self.pick(PEOPLE);
        let id = self.some_queue(p);
        let at = self.shelves[p].iter().position(|q| q.id == id);
        let parked = at.filter(|&at| self.shelves[p][at].active.is_none());
        let mut slot = self.open(p).await;
        let mut next = self.shelves[p].clone();
        let mut dropped = Vec::new();
        let what = match self.pick(7) {
            0 => {
                let made = slot.create(Some("new".into())).unwrap();
                let place = usize::from(self.active(p).is_some());
                forget_finishing(&mut next);
                next.insert(
                    place,
                    Queue {
                        id: made.id,
                        name: Some("new".into()),
                        songs: Vec::new(),
                        active: None,
                        last: Vec::new(),
                        finishing: None,
                    },
                );
                "create"
            },
            1 => {
                assert_eq!(slot.rename(id, Some("named".into())), at.is_some());
                let Some(at) = at else { return };
                next[at].name = Some("named".into());
                "rename"
            },
            2 => {
                // Destroying an active queue leaves its songs where they are,
                // which only clearing does, and it takes them out too.
                if self.door && at.is_some() && parked.is_none() {
                    return;
                }
                assert_eq!(slot.destroy(id).is_some(), at.is_some());
                let Some(at) = at else { return };
                dropped = next.remove(at).songs;
                "destroy"
            },
            3 => {
                let switched = slot.switch(id);
                if self.active(p).is_some() {
                    assert_eq!(switched, Err(SwitchRefused::SlotBusy));
                    self.count("switch: busy");
                    return;
                }
                let Some(at) = at else {
                    assert_eq!(switched, Err(SwitchRefused::Unknown));
                    self.count("switch: unknown");
                    return;
                };
                assert_eq!(switched, Ok(()));
                let queue = next.remove(at);
                if at != 0 {
                    forget_finishing(&mut next);
                }
                next.insert(0, queue);
                "switch"
            },
            4 => {
                let name = self.new_name();
                let linked = self.chance(60);
                let song = SavedSong {
                    link: linked.then(|| link(&name)),
                    title: Some(name.clone()),
                    // Words alone have no length.
                    duration: linked.then(|| Duration::from_secs(LENGTH)),
                    ..SavedSong::default()
                };
                let added = slot.add(id, vec![song]);
                let Some(at) = parked else {
                    assert_eq!(added, Err(NotParked));
                    self.gone.insert(name);
                    self.count("add: not parked");
                    return;
                };
                assert_eq!(added, Ok(()));
                next[at].songs.push(Kept {
                    name,
                    linked,
                    at: 0,
                });
                "add"
            },
            5 => {
                let Some(at) = parked else {
                    let song = SavedSong::default();
                    assert_eq!(slot.remove(id, 0, &song), Err(NotParked));
                    self.count("shelf remove: not parked");
                    return;
                };
                if next[at].songs.is_empty() {
                    return;
                }
                let which = self.pick(next[at].songs.len());
                let Whereabouts::Parked { songs, .. } = &slot.queues().nth(at).unwrap().at else {
                    panic!("active");
                };
                let song = songs[which].clone();
                assert_eq!(slot.remove(id, which, &song), Ok(true));
                dropped = vec![next[at].songs.remove(which)];
                "shelf remove"
            },
            _ => {
                // Only once nothing of theirs is left where it is active.
                let Some(g) = self.active(p) else { return };
                let mut left = self.servers[g].songs();
                if left.any(|s| s.owner == Some(p) && s.kind == Kind::Own) {
                    return;
                }
                slot.used_up().unwrap();
                next.remove(0);
                "used_up"
            },
        };
        self.note(format!("{p}: {what} (queue {at:?})"));
        self.commit(&mut slot).await;
        self.gone.extend(dropped.into_iter().map(|s| s.name));
        self.shelves[p] = next;
        // A new queue drops one from a full shelf, and no more.
        if what == "create" && self.shelves[p].len() > self.limit {
            let fallen = self.shelves[p].pop().expect("over the limit");
            self.gone.extend(fallen.songs.into_iter().map(|s| s.name));
            self.count("fell off");
        }
        self.count(what);
    }

    async fn game_step(&mut self) {
        let g = self.pick(GUILDS);
        if self.game[g] {
            self.data.release_playback(guild(g));
            self.count("game off");
        } else if self.chance(40) {
            self.data
                .claim_playback(guild(g), PlaybackOwner::Game)
                .unwrap();
            self.count("game on");
        } else {
            return;
        }
        self.game[g] = !self.game[g];
        self.note(format!("game in {g}: {}", self.game[g]));
    }

    /// Whose queue an emptied `g` saves or destroys: those active there with
    /// a song in it, each with what a save takes. `comes`: the playing song is
    /// taken. Read before the list goes.
    fn leaving(&self, g: usize, comes: bool) -> Vec<Leaving> {
        (0..PEOPLE)
            .filter(|&p| self.active(p) == Some(g) && self.has_own(p, g))
            .map(|p| {
                let (taken, _, finishing) = self.to_take(p, g, comes);
                (p, taken, finishing)
            })
            .collect()
    }

    /// What an emptied room, emptied by `member`, does to them: their own is
    /// destroyed, the others' parked with no image. With `ends`, a song a saved
    /// queue was finishing there goes the same way. How many others' songs were
    /// saved.
    fn emptied(
        &mut self,
        g: usize,
        member: Option<usize>,
        leaving: Vec<Leaving>,
        ends: bool,
    ) -> usize {
        let finishing: Vec<usize> = (0..PEOPLE)
            .filter(|&p| {
                let front = self.shelves[p].first().and_then(|q| q.finishing.as_ref());
                ends && front.is_some_and(|(there, _)| *there == g)
            })
            .collect();
        let mut saved = 0;
        // Whoever's bought song or copy plays is looked at too, which retires
        // a queue with nothing of theirs left here.
        let playing = self.servers[g].playing.as_ref().and_then(|s| s.owner);
        if let Some(p) = playing.filter(|&p| self.active(p) == Some(g) && !self.has_own(p, g)) {
            self.shelves[p].remove(0);
        }
        for (p, taken, left) in leaving {
            if member == Some(p) {
                // The songs go with the list.
                self.shelves[p].remove(0);
                self.count("leave: destroyed");
                continue;
            }
            saved += usize::from(!taken.is_empty());
            self.saved(p, g, taken, left, None);
        }
        for p in finishing {
            if member == Some(p) {
                forget_finishing(&mut self.shelves[p]);
            } else if self.fetch(p) {
                saved += 1;
                self.count("finishing: saved by an emptied room");
            }
        }
        saved
    }

    /// Every song left in `g` goes with the room.
    fn swept(&mut self, g: usize) {
        let server = std::mem::take(&mut self.servers[g]);
        let names = server.playing.into_iter().chain(server.waiting);
        self.gone.extend(names.map(|song| song.name));
    }

    /// `/clear`, `/stop`, `/leave` or a kick.
    async fn empty_step(&mut self) {
        let (p, g) = (self.pick(PEOPLE), self.pick(GUILDS));
        let how = self.pick(4);
        let cx = ops::OpCx {
            data: self.data.clone(),
            guild_id: guild(g),
            actor: Actor::web(user(p), "test"),
            ..cx_offline()
        };
        let songs = self.entries(g).len();
        // The names must be known before the list goes. `/clear` lets the
        // playing song finish.
        let ends = how != 0;
        let leaving = self.leaving(g, ends);
        match how {
            0 => {
                self.note(format!("{p} clears {g}"));
                let cleared = ops::clear(&cx).await;
                if self.game[g] {
                    assert!(matches!(cleared, Err(OpRefused::GameInProgress)));
                    self.count("clear: game");
                } else if songs <= 1 {
                    assert!(matches!(cleared, Err(OpRefused::QueueEmpty)));
                    self.count("clear: nothing to clear");
                } else {
                    let saved = self.emptied(g, Some(p), leaving, ends);
                    let done = cleared.expect("cleared");
                    assert_eq!(done.outcome().saved, saved, "saved");
                    // Only what plays stays; with nothing playing, a front
                    // still loading that is not the clearer's.
                    let left = self.entries(g);
                    assert!(left.len() <= 1, "{left:?}");
                    // A copy that plays may share its name with one that waits, and
                    // goes.
                    let silent = self.servers[g].playing.is_none();
                    let keep = left.first().filter(|_| silent).map(|e| self.name_of(e));
                    let server = &mut self.servers[g];
                    let waiting = std::mem::take(&mut server.waiting);
                    let (stays, goes): (Vec<_>, Vec<_>) = waiting
                        .into_iter()
                        .partition(|s| Some(&s.name) == keep.as_ref());
                    server.waiting = stays;
                    self.gone.extend(goes.into_iter().map(|s| s.name));
                    self.count("clear");
                    if saved > 0 {
                        self.count("clear: saved");
                    }
                }
            },
            1 => {
                self.note(format!("{p} stops {g}"));
                let stopped = ops::stop(&cx).await;
                if self.game[g] {
                    assert!(matches!(stopped, Err(OpRefused::GameInProgress)));
                    self.count("stop: game");
                } else if songs == 0 {
                    assert!(matches!(stopped, Err(OpRefused::NothingPlaying)));
                    self.count("stop: nothing playing");
                } else {
                    let saved = self.emptied(g, Some(p), leaving, ends);
                    assert_eq!(stopped.expect("stopped").outcome().saved, saved);
                    assert!(self.entries(g).is_empty());
                    self.swept(g);
                    self.count("stop");
                    if saved > 0 {
                        self.count("stop: saved");
                    }
                }
            },
            _ => {
                let member = (how == 2).then_some(p);
                let saved = if member.is_some() {
                    self.note(format!("{p} makes the bot leave {g}"));
                    let left = ops::leave(&cx).await.expect("left");
                    left.outcome().saved
                } else {
                    self.note(format!("the bot is kicked from {g}"));
                    let by = Actor::bot(BotReason::Kicked);
                    disconnect(&self.data, guild(g), by).await.expect("left")
                };
                assert_eq!(saved, self.emptied(g, member, leaving, ends));
                self.swept(g);
                assert!(self.data.queues.leaving(guild(g)).is_empty());
                // The bot comes back, to a list made anew. The offline voice
                // is one for every server.
                self.data.voices.move_offline(Some(ChannelId::new(5)));
                let queue = self.data.queues.get(guild(g));
                queue.set_mode(self.mode);
                queue.seed_shuffles(self.trace.seed * 16 + g as u64);
                if member.is_some() {
                    self.count("leave");
                    if saved > 0 {
                        self.count("leave: saved");
                    }
                } else {
                    if self.game[g] {
                        self.count("kick: during a game");
                    }
                    self.count("kick");
                    if saved > 0 {
                        self.count("kick: saved");
                    }
                }
            },
        }
    }

    /// The playing song of a server is somewhere else in itself.
    async fn seek(&mut self) {
        let g = self.pick(GUILDS);
        if self.servers[g].playing.is_none() {
            return;
        }
        // Often near an end, which a pick at random seldom finds.
        let to = match self.pick(10) {
            0 => self.pick(5) as u64,
            1 => LENGTH - 1 - self.pick(12) as u64,
            _ => self.pick(LENGTH as usize) as u64,
        };
        self.seek_to(g, to).await;
    }

    async fn seek_to(&mut self, g: usize, to: u64) {
        let queue = self.data.queues.get(guild(g));
        let id = self.entries(g)[0].id;
        queue.seek(id, Duration::from_secs(to), None).await;
        let song = self.servers[g].playing.as_mut().expect("plays");
        song.at = to;
        let name = song.name.clone();
        self.note(format!("{name} in {g} is {to} s in"));
        self.count("seek");
    }

    /// Someone has been out of the voice channel for two minutes.
    async fn two_minutes(&mut self) {
        let p = self.pick(PEOPLE);
        let Some(g) = self.active(p).filter(|&g| !self.game[g]) else {
            return;
        };
        let (_, used_up) = self.settled_slot(p);
        let image = self.image();
        let (taken, stayed, finishing) = self.to_take(p, g, false);
        let mut slot = self.open(p).await;
        let before = self.stored();
        if door::settle(&self.data, &mut slot) {
            slot.keep();
        }
        self.note(format!("{p} has left {g} (image {image:?})"));
        if used_up {
            self.shelves[p].remove(0);
        } else {
            let (songs, actor) = (taken.len(), Actor::bot(BotReason::Left));
            let as_ = PlaybackOwner::Free;
            let parked =
                park_from_server_as(&self.data, &mut slot, actor, image, Playing::Finishes, as_)
                    .await;
            let moved = Moved {
                songs,
                stayed,
                copied: image.is_some() && songs > 0,
            };
            assert_eq!(parked.expect("parked"), moved);
            if finishing.is_some() {
                self.count("two minutes: finishing");
            }
            self.saved(p, g, taken, finishing, image);
            self.count("two minutes");
        }
        self.commit(&mut slot).await;
        drop(slot);
        for g in 0..GUILDS {
            self.data.queues.get(guild(g)).settled().await;
        }
        self.check_places(&before);
    }

    /// As the keeper does: a queue whose finishing song is over is seen to.
    async fn retire(&mut self) {
        for (user, _) in self.data.slots.finishing() {
            let mut slot = self.data.slots.open(user).await.unwrap();
            if door::settle(&self.data, &mut slot) {
                self.commit(&mut slot).await;
            }
        }
        for p in 0..PEOPLE {
            let finishing = self.shelves[p].first().and_then(|q| q.finishing.clone());
            let Some((g, name)) = finishing else { continue };
            let playing = self.servers[g].playing.as_ref();
            if playing.is_none_or(|song| song.name != name) {
                forget_finishing(&mut self.shelves[p]);
                self.count("finishing: ended");
            }
        }
    }

    /// `/pause` or `/resume`.
    async fn pause(&mut self) {
        let g = self.pick(GUILDS);
        if self.game[g] {
            return;
        }
        let paused = self.chance(65);
        let any = !self.entries(g).is_empty();
        let queue = self.data.queues.get(guild(g));
        assert_eq!(queue.set_paused(paused), any);
        if !any {
            return;
        }
        self.note(format!("paused in {g}: {paused}"));
        let server = &mut self.servers[g];
        if server.playing.is_some() {
            server.paused = paused;
            self.count(if paused { "pause" } else { "resume" });
        } else {
            server.armed = paused;
            self.count("pause: nothing playing");
        }
    }

    /// `/repeat`.
    async fn repeat(&mut self) {
        let g = self.pick(GUILDS);
        if self.game[g] || self.servers[g].playing.is_none() {
            return;
        }
        let on = self.chance(75);
        assert!(self.data.queues.get(guild(g)).set_looping(on));
        self.servers[g].repeating = on;
        self.note(format!("repeat in {g}: {on}"));
        self.count("repeat");
        // Often in its last seconds, where only repeat keeps it.
        if on && self.chance(60) {
            let to = LENGTH - 1 - self.pick(9) as u64;
            self.seek_to(g, to).await;
        }
    }

    async fn step(&mut self) {
        match self.pick(126) {
            120..124 => self.pause().await,
            124.. => self.repeat().await,
            100..112 => self.seek().await,
            112..120 => self.two_minutes().await,
            0..24 => self.play().await,
            24..32 => self.look_up().await,
            32..40 => self.finish().await,
            40..44 => self.skip().await,
            44..48 => self.remove().await,
            48..55 => self.drag().await,
            55..59 => self.shuffle().await,
            59..68 => self.save_step().await,
            68..74 => self.load_step().await,
            74..82 if self.door && self.chance(50) => self.bring_step().await,
            74..82 => self.move_step().await,
            82..85 => self.reclaim_step().await,
            85..88 => {
                let p = self.pick(PEOPLE);
                self.make_room(p).await;
            },
            88..94 => self.shelf_step().await,
            94..97 => self.empty_step().await,
            _ => self.game_step().await,
        }
    }

    // ---- what must hold after each step ----

    fn ids(&self, lists: &[Vec<QueueEntry>]) -> Vec<Vec<Uuid>> {
        lists
            .iter()
            .map(|list| list.iter().map(|e| e.id).collect())
            .collect()
    }

    /// Each list as it is kept, which is not always as it plays.
    fn stored(&self) -> Vec<Vec<QueueEntry>> {
        (0..GUILDS)
            .map(|g| self.data.queues.get(guild(g)).stored())
            .collect()
    }

    /// A move leaves the other entries in their order and adds at the end. A
    /// ready entry may take the front when the front leaves or is loading.
    fn check_places(&self, before: &[Vec<QueueEntry>]) {
        for (g, (before, after)) in before.iter().zip(self.stored()).enumerate() {
            let before: Vec<Uuid> = before.iter().map(|e| e.id).collect();
            let after: Vec<Uuid> = after.iter().map(|e| e.id).collect();
            let promoted = usize::from(after.first() != before.first());
            let rest = after.get(promoted..).unwrap_or_default();
            let kept: Vec<_> = before.iter().filter(|id| rest.contains(id)).collect();
            assert!(rest.len() >= kept.len());
            let (old, new) = rest.split_at(kept.len());
            assert_eq!(old.iter().collect::<Vec<_>>(), kept, "{g} was reordered");
            let added = new.iter().all(|id| !before.contains(id));
            assert!(added, "{g} has something new that is not last");
        }
    }

    /// Hold the lists against the model. Which of the waiting songs started,
    /// when nothing was playing, is the queue's to choose.
    fn check_servers(&mut self) {
        for g in 0..GUILDS {
            let entries = self.entries(g);
            let playing = entries.first().filter(|e| !e.pending);
            let playing_name = playing.map(|e| self.name_of(e));
            match (&self.servers[g].playing, &playing_name) {
                (Some(song), name) => {
                    assert_eq!(Some(&song.name), name.as_ref(), "what plays in {g} changed");
                },
                (None, Some(name)) => {
                    let song = self.servers[g].take_waiting(name);
                    assert_eq!(song.place, None, "{name} plays while loading");
                    let server = &mut self.servers[g];
                    server.playing = Some(song);
                    server.paused = std::mem::take(&mut server.armed);
                    server.repeating = false;
                    if server.paused {
                        self.count("a paused room started the next");
                    }
                },
                (None, None) => {
                    let ready = self.servers[g].waiting.iter().any(|s| s.place.is_none());
                    let loading = entries.iter().any(|e| e.pending);
                    assert!(!ready || loading, "{g} is silent with a song ready");
                },
            }
            // A list with nothing in it forgets the pause it was to start with.
            self.servers[g].armed &= !entries.is_empty();
            let paused = self.servers[g].playing.is_some() && self.servers[g].paused;
            let queue = self.data.queues.get(guild(g));
            assert_eq!(queue.paused(), paused, "paused, in {g}");
            if let Some(song) = &self.servers[g].playing {
                let position = self.data.queues.get(guild(g)).position();
                let at = position.expect("it plays").1.as_secs();
                assert_eq!(at, song.at, "how far into {} is, in {g}", song.name);
            }
            let mut real: Vec<_> = entries
                .iter()
                .skip(usize::from(playing.is_some()))
                .map(|e| {
                    let standing = format!("{:?}", e.standing);
                    let at = secs_of(e.start_at);
                    (self.name_of(e), e.requester_id(), standing, e.pending, at)
                })
                .collect();
            real.sort();
            let names: BTreeSet<_> = real.iter().map(|r| &r.0).collect();
            assert_eq!(names.len(), real.len(), "a song waits twice in {g}");
            let shown = |s: &Song| {
                let owner = s.owner.map_or(UserId::new(1), user);
                let standing = format!("{:?}", s.kind.standing());
                let loading = s.place.is_some();
                (s.name.clone(), Some(owner), standing, loading, s.at)
            };
            let mut model: Vec<_> = self.servers[g].waiting.iter().map(shown).collect();
            model.sort();
            if let (Some(song), Some(entry)) = (&self.servers[g].playing, playing) {
                assert_eq!(entry.standing, song.kind.standing(), "{}", song.name);
                assert_eq!(entry.requester_id(), shown(song).1, "{}", song.name);
            }
            assert_eq!(real, model, "the list of {g}");
        }
    }

    async fn check_shelves(&self) {
        for p in 0..PEOPLE {
            let slot = self.open(p).await;
            let kept = |songs: &[SavedSong], exact: bool| -> Vec<Kept> {
                songs
                    .iter()
                    .map(|s| Kept {
                        name: s.metadata().title.expect("titled"),
                        linked: s.metadata().source_url.is_some(),
                        at: secs_of(s.at.filter(|_| exact)),
                    })
                    .collect()
            };
            let real: Vec<_> = slot
                .queues()
                .map(|q| {
                    let (songs, active, finishing) = match &q.at {
                        // As last known: where it was in a song may be old.
                        Whereabouts::Active { guild, last } => {
                            let active = Some(guild.get() as usize - 1);
                            (kept(last, false), active, None)
                        },
                        Whereabouts::Parked {
                            songs, finishing, ..
                        } => {
                            let there = finishing.map(|(g, _)| g.get() as usize - 1);
                            (kept(songs, true), None, there)
                        },
                    };
                    (q.id, q.name.clone(), songs, active, finishing)
                })
                .collect();
            let model: Vec<_> = self.shelves[p]
                .iter()
                .map(|q| {
                    let songs = if q.active.is_some() {
                        q.last.iter().map(|k| Kept { at: 0, ..k.clone() }).collect()
                    } else {
                        q.songs.clone()
                    };
                    let there = q.finishing.as_ref().map(|f| f.0);
                    (q.id, q.name.clone(), songs, q.active, there)
                })
                .collect();
            assert_eq!(real, model, "the shelf of {p}");
            // Only the slot is active, so in one server only.
            assert!(real.iter().skip(1).all(|q| q.3.is_none() && q.4.is_none()));
        }
    }

    /// Through the door only: a song of someone's own that waits, and could be
    /// brought, is where their slot is active.
    fn check_slot(&self) {
        for (g, server) in self.servers.iter().enumerate() {
            for song in &server.waiting {
                let Some(p) = song.owner else { continue };
                if song.kind == Kind::Own && song.lasting {
                    assert_eq!(self.active(p), Some(g), "{} of {p}'s", song.name);
                }
            }
        }
    }

    /// A song that waits is in one place, a copy aside, and every song made is
    /// somewhere or was done away with.
    fn check_songs(&self) {
        let mut originals = BTreeSet::new();
        let mut somewhere = BTreeSet::new();
        for server in &self.servers {
            somewhere.extend(server.songs().map(|s| s.name.as_str()));
            let playing = server.playing.iter();
            for song in playing.filter(|s| !matches!(s.kind, Kind::Image { .. })) {
                assert!(
                    originals.insert(song.name.as_str()),
                    "{} is twice",
                    song.name
                );
            }
            for song in &server.waiting {
                if !matches!(song.kind, Kind::Image { .. }) {
                    assert!(
                        originals.insert(song.name.as_str()),
                        "{} is twice",
                        song.name
                    );
                }
            }
        }
        for song in self.shelves.iter().flatten().flat_map(|q| &q.songs) {
            somewhere.insert(song.name.as_str());
            assert!(
                originals.insert(song.name.as_str()),
                "{} is twice",
                song.name
            );
        }
        for name in &self.made {
            assert!(
                somewhere.contains(name.as_str()) || self.gone.contains(name),
                "{name} is unaccounted for"
            );
        }
    }

    /// Each person's locked songs in each server, in play order. In
    /// `round_robin`, apart for each owner of the blocks they are in: how the
    /// songs of one person's block fall among another's changes as the others'
    /// songs leave.
    fn locked(&self) -> BTreeMap<(usize, Option<UserId>, Option<UserId>), Vec<Uuid>> {
        let mut locked: BTreeMap<_, Vec<Uuid>> = BTreeMap::new();
        for g in 0..GUILDS {
            let queue = self.data.queues.get(guild(g));
            let blocks = queue.blocks();
            for e in self.entries(g).iter().skip(1) {
                if e.standing == (Standing::Image { locked: true }) {
                    let turn = (self.mode == PlayMode::RoundRobin).then(|| {
                        let block = queue.block_of(e.id);
                        let of = blocks.iter().find(|b| Some(b.id) == block);
                        match of.expect("has one").owner {
                            Requester::User(user) => user,
                            Requester::Auto => UserId::new(1),
                        }
                    });
                    let theirs = locked.entry((g, e.requester_id(), turn)).or_default();
                    theirs.push(e.id);
                }
            }
        }
        locked
    }

    async fn run(&mut self) {
        for step in 0..STEPS {
            let locked = self.locked();
            self.step().await;
            for g in 0..GUILDS {
                self.data.queues.get(guild(g)).settled().await;
            }
            self.retire().await;
            self.check_servers();
            self.check_shelves().await;
            self.check_songs();
            if self.door {
                self.check_slot();
            }
            if step % 10 == 9 {
                self.flush().await;
            }
            // A locked image is not reordered.
            let now = self.locked();
            for (who, before) in locked {
                let after = now.get(&who).cloned().unwrap_or_default();
                let kept: Vec<_> = before.iter().filter(|id| after.contains(id)).collect();
                let order: Vec<_> = after.iter().filter(|id| before.contains(id)).collect();
                assert_eq!(order, kept, "locked songs were reordered");
            }
            let two = (0..PEOPLE).any(|p| {
                let has = |s: &&Server| s.songs().any(|x| x.owner == Some(p));
                self.servers.iter().filter(has).count() > 1
            });
            if two {
                self.count("a person in two servers");
            }
        }
    }
}

#[tokio::test]
async fn random_runs_keep_the_rules() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for seed in 0..RUNS {
        let mut world = World::new(seed);
        world.run().await;
        for (what, n) in &world.counts {
            *counts.entry(what).or_default() += n;
        }
    }
    println!("{counts:#?}");
    let never: Vec<_> = EXERCISED
        .iter()
        .filter(|what| !counts.contains_key(*what))
        .collect();
    assert!(never.is_empty(), "never exercised: {never:?}");
    // Kept from going thin: a pick at random seldom finds these.
    for what in ["reclaim", "remove: locked"] {
        assert!(counts[what] >= 50, "{what}: {}", counts[what]);
    }
}

#[tokio::test]
async fn a_seed_replays() {
    let mut runs = Vec::new();
    for _ in 0..2 {
        let mut world = World::new(5);
        world.run().await;
        let lists: Vec<_> = (0..GUILDS).map(|g| world.order(g)).collect();
        runs.push((std::mem::take(&mut world.trace.steps), lists));
    }
    assert_eq!(runs[0], runs[1]);
}
