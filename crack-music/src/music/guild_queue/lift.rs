//! One person's songs as a whole: lifted out of a guild's queue, copied and
//! left as an image, and put down into another.

use super::{Block, Dropped, GuildQueue, Item, Place, Reservation, State};
use crate::{
    music::{
        audit::Actor,
        held::held_of,
        pick_up::{resume_point, PickUp},
        player::{PlayLink, PlaySource},
        policy::Playing,
        queue::new_track,
        turn::Turn,
        view::{QueueEntry, Requester, Standing},
    },
    saved_song::SavedSong,
};
use crack_types::QueryType;
use serenity::all::{ChannelId, UserId};
use std::{collections::HashSet, sync::Arc, time::Duration};
use uuid::Uuid;

/// The songs of one person taken or copied from a queue.
#[must_use = "a lifted song is in no list: keep it on a shelf"]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Lifted {
    pub songs: Vec<SavedSong>,
    /// How many could not be brought back elsewhere, having no lasting link or
    /// nothing to look up; they stayed as they were.
    pub stayed: usize,
    /// The owner's playing entry, left to finish: see [`Playing::Finishes`].
    pub finishing: Option<Uuid>,
}

/// What putting songs into a queue made.
#[derive(Debug, Default)]
pub struct PutDown {
    /// How many went in ready to play.
    pub ready: usize,
    /// The places held for the others, each with what to look up for it.
    pub loading: Vec<(Reservation, QueryType)>,
    /// How many were playing there already, and are the owner's again.
    pub kept: usize,
}

impl Item {
    /// The entry as a song to keep. `None`: [`GuildQueue::put_down`] could not
    /// bring it back.
    fn song(&self) -> Option<SavedSong> {
        self.kept().filter(|song| song.query().is_some())
    }

    /// What of the entry would last.
    fn kept(&self) -> Option<SavedSong> {
        let at = self.entry.start_at;
        if !self.ready() {
            let song = self.asked.as_ref().and_then(SavedSong::of_asked);
            return song.map(|song| SavedSong { at, ..song });
        }
        let mut meta = self.entry.meta.clone().unwrap_or_default();
        if meta.source_url.is_none() {
            if let Some(PlayLink::Url(link) | PlayLink::Lavalink(link)) = &self.link {
                meta.source_url = Some(link.clone());
            }
        }
        SavedSong::from_playing(&meta).map(|song| SavedSong { at, ..song })
    }
}

impl State {
    /// Mark those of `gone` still being looked up as having moved.
    fn mark_moved(&self, gone: &[QueueEntry]) {
        for item in &self.entries {
            if gone.iter().any(|entry| entry.id == item.entry.id) {
                if let Some(moved) = &item.moved {
                    moved.set();
                }
            }
        }
    }

    /// The waiting entries of `owner`'s image, in play order: those whose
    /// lock `which` accepts.
    fn image_of(&self, owner: UserId, which: impl Fn(bool) -> bool) -> Vec<QueueEntry> {
        self.waiting_of(owner)
            .into_iter()
            .map(|at| &self.entries[at].entry)
            .filter(|entry| matches!(entry.standing, Standing::Image { locked } if which(locked)))
            .cloned()
            .collect()
    }

    /// The playing entry is about to be taken away: a paused room stays paused,
    /// so what is next starts so.
    fn keep_paused(&mut self) {
        self.hold |= self.paused;
    }

    /// The entry the player has, when `owner` asked for it.
    fn playing_of(&self, owner: UserId) -> Option<&Item> {
        let front = self.entries.front()?;
        let theirs = front.entry.requester == Some(Requester::User(owner));
        (theirs && self.playing == Some(front.entry.id)).then_some(front)
    }

    /// The playing `item` as a song to take elsewhere, from where it is to
    /// pick up. `None`: it has no lasting link, or only seconds are left and it
    /// is not on repeat.
    fn picked_up(&self, item: &Item) -> Option<SavedSong> {
        let song = item.song()?;
        let clock = self.clock.as_ref().filter(|c| c.id == item.entry.id);
        let position = clock.map_or(Duration::ZERO, |c| c.position(self.looping));
        let at = match resume_point(position, item.entry.duration()) {
            // On repeat there is no end to be near.
            PickUp::Over if !self.looping => return None,
            PickUp::Over | PickUp::FromTheTop => None,
            PickUp::At(at) => Some(at),
        };
        Some(SavedSong { at, ..song })
    }

    /// The playing song of `owner`'s own, as [`Self::picked_up`] has it.
    fn own_picked_up(&self, owner: UserId) -> Option<SavedSong> {
        let item = self.playing_of(owner).filter(|item| is_own(item, owner))?;
        self.picked_up(item)
    }

    /// Where `owner`'s waiting entries are stored, in play order: all they
    /// asked for but the one that is playing. In the order [`Self::noted`] has
    /// them, where it does; what came since is last.
    fn waiting_of(&self, owner: UserId) -> Vec<usize> {
        let mut waiting: Vec<usize> = self
            .order()
            .into_iter()
            .filter(|&at| {
                let entry = &self.entries[at].entry;
                entry.requester == Some(Requester::User(owner)) && self.playing != Some(entry.id)
            })
            .collect();
        if !self.noted.is_empty() {
            waiting.sort_by_key(|&at| {
                let id = self.entries[at].entry.id;
                let at = self.noted.iter().position(|noted| *noted == id);
                at.unwrap_or(usize::MAX)
            });
        }
        waiting
    }
}

/// Whether `item` is a song of `owner`'s own.
fn is_own(item: &Item, owner: UserId) -> bool {
    item.entry.requester == Some(Requester::User(owner)) && item.entry.standing == Standing::Own
}

fn owners_in(st: &State) -> Vec<UserId> {
    let mut owners = Vec::new();
    for item in &st.entries {
        if let Some(Requester::User(user)) = item.entry.requester {
            if item.entry.standing == Standing::Own && !owners.contains(&user) {
                owners.push(user);
            }
        }
    }
    owners
}

impl GuildQueue {
    /// Take `owner`'s own songs out, the playing one first as `playing` says;
    /// also the entries that left.
    pub(crate) fn lift(&self, owner: UserId, playing: Playing) -> (Lifted, Vec<QueueEntry>) {
        let mut st = self.st();
        let mut lifted = Lifted::default();
        let mut gone = Vec::new();
        if let Some(item) = st.playing_of(owner).filter(|i| is_own(i, owner)) {
            match (playing, item.song()) {
                (Playing::Finishes, Some(_)) => lifted.finishing = Some(item.entry.id),
                (Playing::Finishes, None) => {},
                (Playing::Comes | Playing::Saved, None) => lifted.stayed += 1,
                (Playing::Comes | Playing::Saved, Some(_)) => {
                    if let Some(song) = st.picked_up(item) {
                        lifted.songs.push(song);
                        gone.push(item.entry.clone());
                    }
                },
            }
        }
        if let Some(id) = gone.first().map(|entry| entry.id) {
            st.moved_away.insert(id);
            st.keep_paused();
        }
        for at in st.waiting_of(owner) {
            let item = &st.entries[at];
            if item.entry.standing != Standing::Own {
                continue;
            }
            match item.song() {
                Some(song) => {
                    lifted.songs.push(song);
                    gone.push(item.entry.clone());
                },
                None => lifted.stayed += 1,
            }
        }
        st.mark_moved(&gone);
        self.take_listed(&mut st, &gone);
        (lifted, gone)
    }

    /// Whether the player has the entry `id`.
    pub(crate) fn is_playing(&self, id: Uuid) -> bool {
        self.st().playing == Some(id)
    }

    /// Who asked for what is playing, whatever its standing.
    pub(crate) fn playing_requester(&self) -> Option<UserId> {
        let st = self.st();
        let front = st
            .entries
            .front()
            .filter(|i| st.playing == Some(i.entry.id))?;
        match front.entry.requester {
            Some(Requester::User(user)) => Some(user),
            _ => None,
        }
    }

    /// The song of `owner`'s that is playing and would go with their queue:
    /// the entry `finishing` if given, whatever its standing, else one of
    /// their own.
    pub(crate) fn playing_song(&self, owner: UserId, finishing: Option<Uuid>) -> Option<SavedSong> {
        let st = self.st();
        match finishing {
            None => st.own_picked_up(owner),
            Some(id) => {
                let item = st.playing_of(owner).filter(|i| i.entry.id == id)?;
                st.picked_up(item)
            },
        }
    }

    /// [`Self::playing_song`] as it is shown: whatever its place, and an upload
    /// too. Also whether [`Self::own_songs`] lists it, first.
    pub(crate) fn shown_playing(
        &self,
        owner: UserId,
        finishing: Option<Uuid>,
    ) -> Option<(SavedSong, bool)> {
        let st = self.st();
        let item = st.playing_of(owner).filter(|item| match finishing {
            None => is_own(item, owner),
            Some(id) => item.entry.id == id,
        })?;
        let listed = finishing.is_none() && st.own_picked_up(owner).is_some();
        Some((item.kept().unwrap_or_default(), listed))
    }

    /// Fetch the playing entry `id` of `owner`'s: their own is taken out, and
    /// also returned; an image of it plays on. `None`: it is not playing, or
    /// only seconds are left of it.
    pub(crate) fn fetch_playing(
        &self,
        owner: UserId,
        id: Uuid,
    ) -> Option<(SavedSong, Option<QueueEntry>)> {
        let mut st = self.st();
        let item = st.playing_of(owner).filter(|i| i.entry.id == id)?;
        let song = st.picked_up(item)?;
        let gone = is_own(item, owner).then(|| item.entry.clone());
        if let Some(entry) = &gone {
            st.moved_away.insert(entry.id);
            st.keep_paused();
            self.take_listed(&mut st, std::slice::from_ref(entry));
        }
        Some((song, gone))
    }

    /// Make what is playing `owner`'s own again, if it is theirs and `is`
    /// says so of its entry. Returns it, and whether it was an image.
    fn reclaim_if(&self, owner: UserId, is: impl Fn(&Item) -> bool) -> Option<(QueueEntry, bool)> {
        let mut st = self.st();
        let id = st.playing_of(owner).filter(|item| is(item))?.entry.id;
        let front = st.entries.front_mut().filter(|i| i.entry.id == id)?;
        let image = matches!(front.entry.standing, Standing::Image { .. });
        front.entry.standing = Standing::Own;
        Some((front.entry.clone(), image))
    }

    /// [`Self::reclaim_if`] for the entry `id`.
    pub(crate) fn reclaim_entry(&self, owner: UserId, id: Uuid) -> Option<(QueueEntry, bool)> {
        self.reclaim_if(owner, |item| item.entry.id == id)
    }

    /// [`Self::reclaim_if`] for an image of `song`.
    pub(crate) fn reclaim_image(
        &self,
        owner: UserId,
        song: &SavedSong,
    ) -> Option<(QueueEntry, bool)> {
        self.reclaim_if(owner, |item| {
            matches!(item.entry.standing, Standing::Image { .. })
                && song.link.is_some()
                && item.song().is_some_and(|it| it.link == song.link)
        })
    }

    /// What the waiting songs of `owner`'s loose image are.
    pub(crate) fn loose_image_songs(&self, owner: UserId) -> Vec<SavedSong> {
        let st = self.st();
        st.waiting_of(owner)
            .into_iter()
            .map(|at| &st.entries[at])
            .filter(|item| item.entry.standing == (Standing::Image { locked: false }))
            .filter_map(Item::kept)
            .collect()
    }

    /// Whoever has songs of their own here.
    pub(crate) fn own_owners(&self) -> Vec<UserId> {
        owners_in(&self.st())
    }

    /// Freeze the list for good, as `by` made the bot leave `room`; returns
    /// whoever has songs of their own in it. Both at once, so a song added
    /// later finds the list frozen.
    pub(super) fn freeze(&self, by: &Actor, room: Option<ChannelId>) -> Vec<UserId> {
        let mut st = self.st();
        let looping = st.looping;
        if let Some(clock) = &mut st.clock {
            clock.stop(looping);
        }
        st.note_order();
        st.dropped = Some(Dropped {
            by: by.clone(),
            room,
            saved: HashSet::new(),
        });
        let mut owners = owners_in(&st);
        // Their shelf may be remembering it, though it is an image here.
        let front = st
            .entries
            .front()
            .filter(|i| st.playing == Some(i.entry.id));
        if let Some(Requester::User(user)) = front.and_then(|i| i.entry.requester) {
            if !owners.contains(&user) {
                owners.push(user);
            }
        }
        owners
    }

    /// How this list was dropped; `None` while it is its server's.
    pub(crate) fn dropped(&self) -> Option<Dropped> {
        self.st().dropped.clone()
    }

    /// Note that `owner`'s songs from this dropped list are on their shelf.
    pub(crate) fn mark_saved(&self, owner: UserId) {
        if let Some(dropped) = &mut self.st().dropped {
            dropped.saved.insert(owner);
        }
    }

    /// Tell whoever looks up `owner`'s places still loading that they moved:
    /// those [`Self::take_left`] would save.
    pub(crate) fn mark_moving(&self, owner: UserId) {
        let st = self.st();
        let own: Vec<QueueEntry> = st
            .waiting_of(owner)
            .into_iter()
            .map(|at| &st.entries[at])
            .filter(|item| item.entry.standing == Standing::Own && item.song().is_some())
            .map(|item| item.entry.clone())
            .collect();
        st.mark_moved(&own);
    }

    /// Take every entry of `owner`'s own out of a dropped list, the playing
    /// one too, and return what [`Self::lift`] would have taken. With `keep`,
    /// the places still being looked up are marked as moved. `None`: there is
    /// nothing of theirs here.
    pub(crate) fn take_left(&self, owner: UserId, keep: bool) -> Option<(Lifted, Vec<QueueEntry>)> {
        let mut st = self.st();
        if !owners_in(&st).contains(&owner) {
            return None;
        }
        let mut lifted = Lifted::default();
        let mut gone = Vec::new();
        if let Some(item) = st.playing_of(owner).filter(|i| is_own(i, owner)) {
            if let Some(song) = st.picked_up(item) {
                lifted.songs.push(song);
                gone.push(item.entry.clone());
            } else if item.song().is_none() {
                lifted.stayed += 1;
            }
        }
        for at in st.waiting_of(owner) {
            let item = &st.entries[at];
            if item.entry.standing != Standing::Own {
                continue;
            }
            match item.song() {
                Some(song) => {
                    lifted.songs.push(song);
                    gone.push(item.entry.clone());
                },
                None => lifted.stayed += 1,
            }
        }
        if keep {
            st.mark_moved(&gone);
        }
        st.entries.retain(|item| !is_own(item, owner));
        Some((lifted, gone))
    }

    /// `owner`'s own songs here. `None`: none of them waits, loads or plays.
    /// Else those that could be taken elsewhere, the playing one first, then
    /// those waiting in play order.
    pub(crate) fn own_songs(&self, owner: UserId) -> Option<Vec<SavedSong>> {
        let st = self.st();
        let own = |item: &Item| is_own(item, owner);
        if !st.entries.iter().any(own) {
            return None;
        }
        let waiting = st.waiting_of(owner).into_iter().map(|at| &st.entries[at]);
        let waiting = waiting.filter(|item| own(item)).filter_map(Item::song);
        Some(st.own_picked_up(owner).into_iter().chain(waiting).collect())
    }

    /// Mark what [`Self::lift`] would take as an image, the one playing on
    /// included, and give every entry of `owner`'s image the newer lock; also
    /// the entries that changed.
    pub(crate) fn copy(
        &self,
        owner: UserId,
        locked: bool,
        playing: Playing,
    ) -> (Lifted, Vec<QueueEntry>) {
        let mut st = self.st();
        let image = Standing::Image { locked };
        let mut copied = Lifted::default();
        let mut marked = Vec::new();
        for item in &mut st.entries {
            let theirs = item.entry.requester == Some(Requester::User(owner));
            if theirs && item.entry.standing == (Standing::Image { locked: !locked }) {
                item.entry.standing = image;
                marked.push(item.entry.clone());
            }
        }
        if let Some(item) = st.playing_of(owner).filter(|i| is_own(i, owner)) {
            let mark = match (playing, item.song()) {
                (Playing::Finishes, Some(_)) => {
                    copied.finishing = Some(item.entry.id);
                    true
                },
                (Playing::Finishes, None) => false,
                (Playing::Comes | Playing::Saved, None) => {
                    copied.stayed += 1;
                    false
                },
                (Playing::Comes | Playing::Saved, Some(_)) => {
                    let song = st.picked_up(item);
                    let came = song.is_some();
                    copied.songs.extend(song);
                    came
                },
            };
            if let Some(front) = st.entries.front_mut().filter(|_| mark) {
                front.entry.standing = image;
                marked.push(front.entry.clone());
            }
        }
        for at in st.waiting_of(owner) {
            let item = &mut st.entries[at];
            if item.entry.standing != Standing::Own {
                continue;
            }
            match item.song() {
                Some(song) => {
                    copied.songs.push(song);
                    item.entry.standing = image;
                    marked.push(item.entry.clone());
                },
                None => copied.stayed += 1,
            }
        }
        (copied, marked)
    }

    /// The waiting entries of `owner`'s own, in play order, each with what
    /// could be taken elsewhere, as [`Self::own_songs`] lists it.
    pub(crate) fn own_waiting(&self, owner: UserId) -> Vec<(Uuid, Option<SavedSong>)> {
        let st = self.st();
        let waiting = st.waiting_of(owner).into_iter().map(|at| &st.entries[at]);
        waiting
            .filter(|item| is_own(item, owner))
            .map(|item| (item.entry.id, item.song()))
            .collect()
    }

    /// Whether a song of `owner`'s own is ready to play here, or playing.
    pub(crate) fn has_own_ready(&self, owner: UserId) -> bool {
        self.st().entries.iter().any(|item| {
            item.ready()
                && item.entry.requester == Some(Requester::User(owner))
                && item.entry.standing == Standing::Own
        })
    }

    /// Remove the waiting entries of `owner`'s image; returns them. With
    /// `moved`, the queue they copy is coming back, so the places still being
    /// looked up are marked as moved and not removed.
    pub(crate) fn end_image(&self, owner: UserId, moved: bool) -> Vec<QueueEntry> {
        let mut st = self.st();
        let gone = st.image_of(owner, |_| true);
        if moved {
            st.mark_moved(&gone);
        }
        self.take_listed(&mut st, &gone);
        gone
    }

    /// Remove the waiting entries of `owner`'s image that nobody locked;
    /// returns them.
    pub(crate) fn end_loose_image(&self, owner: UserId) -> Vec<QueueEntry> {
        let mut st = self.st();
        let gone = st.image_of(owner, |locked| !locked);
        self.take_listed(&mut st, &gone);
        gone
    }

    /// Whether [`Self::end_loose_image`] would remove anything.
    pub(crate) fn has_loose_image(&self, owner: UserId) -> bool {
        !self.st().image_of(owner, |locked| !locked).is_empty()
    }

    /// Remove `gone`, given in play order.
    fn take_listed(&self, st: &mut State, gone: &[QueueEntry]) {
        let mut stop = None;
        // Latest first: the front goes last, and what follows it is chosen
        // from what stays.
        for entry in gone.iter().rev() {
            let Some(at) = st.entries.iter().position(|i| i.entry.id == entry.id) else {
                continue;
            };
            if at == 0 {
                st.sync_turns();
            }
            if let Some((_, stopped)) = self.take_out_with(st, at, false, false) {
                stop = stop.or(stopped);
            }
        }
        st.sync_turns();
        self.reconcile(st, stop);
    }

    /// Queue `songs` on `turn`, in one block at the back that plays in
    /// their order; also the entries added. A song whose link and title are
    /// known goes in ready, any other as a place held for it. One that holds
    /// nothing is left out.
    pub(crate) fn put_down(
        self: &Arc<Self>,
        turn: &Turn,
        label: &str,
        songs: &[SavedSong],
    ) -> (PutDown, Vec<QueueEntry>) {
        let block = Uuid::new_v4();
        let requester = turn.owner();
        let user = match requester {
            Requester::User(user) => Some(user),
            Requester::Auto => None,
        };
        let mut put = PutDown::default();
        let mut items = Vec::with_capacity(songs.len());
        let asked = songs
            .iter()
            .filter_map(|song| Some((song.query()?, song.at)));
        for (query, at) in asked {
            let ready = match &query {
                QueryType::NewYoutubeDl((_, meta)) => {
                    meta.source_url.clone().map(|link| (link, meta.clone()))
                },
                _ => None,
            };
            if let Some((link, meta)) = ready {
                let mut new = new_track(PlaySource::url(link), Some(meta), user).into_new_entry();
                new.entry.start_at =
                    at.filter(|at| new.entry.duration().is_none_or(|length| *at < length));
                put.ready += 1;
                items.push(Item {
                    entry: new.entry,
                    block,
                    link: Some(new.source.link),
                    warm: None,
                    reserved_at: None,
                    asked: None,
                    moved: None,
                });
            } else {
                let mut item = Item::pending(held_of(&query), block, requester);
                item.entry.start_at = at;
                let place = Reservation {
                    queue: self.clone(),
                    id: item.entry.id,
                    block,
                    at: Place::Back,
                    moved: item.moved.clone().unwrap_or_default(),
                };
                put.loading.push((place, query));
                items.push(item);
            }
        }
        if items.is_empty() {
            return (put, Vec::new());
        }
        for item in &mut items {
            turn.stamp(&mut item.entry);
        }
        let added = items.iter().map(|i| i.entry.clone()).collect();
        let mut st = self.st();
        st.blocks
            .push(Block::new(block, requester, label.to_owned(), false, true));
        st.entries.extend(items);
        st.sync_turns();
        self.reconcile(&mut st, None);
        drop(st);
        (put, added)
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests drive the primitives themselves"
)]
mod tests {
    use crate::{
        music::{
            audit::{Action, AuditEvent},
            guild_queue::{Place, Reservation},
            held::held_of,
            ops::{self, test_support::*, Filled, OpRefused, Target},
            play_order::PlayMode,
            player::{FakeCall, PlayLink, PlaySource},
            policy::Playing,
            queue::{self, new_track, QueuedTrack},
            view::{QueueEntry, Requester, Standing},
            MusicData, QueueGuard,
        },
        saved_song::SavedSong,
    };
    use crack_types::{Hint, QueryType};
    use serenity::all::UserId;
    use songbird::input::AuxMetadata;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    const ANN: UserId = UserId::new(100);
    const BOB: UserId = UserId::new(200);
    const MODES: [PlayMode; 2] = [PlayMode::Linear, PlayMode::RoundRobin];

    /// A queue in `mode`, and its audit channel.
    fn server(mode: PlayMode) -> (MusicData, mpsc::Receiver<AuditEvent>) {
        let (tx, rx) = mpsc::channel(256);
        let data = MusicData {
            audit_tx: Some(tx),
            ..test_music_data()
        };
        data.queues.get(GUILD).set_mode(mode);
        (data, rx)
    }

    fn link(title: &str) -> String {
        format!("https://example.invalid/{title}")
    }

    fn track(who: UserId, title: &str) -> QueuedTrack {
        new_track(PlaySource::url(link(title)), Some(titled(title)), Some(who))
    }

    async fn add(g: &QueueGuard, who: UserId, title: &str) -> Uuid {
        queue::enqueue_track_back(g, &turn(Requester::User(who)), track(who, title))
            .await
            .id
    }

    /// A place held for `who` while `words` are looked up.
    async fn hold(g: &QueueGuard, who: UserId, words: &str) -> Reservation {
        let held = held_of(&QueryType::Keywords(words.to_owned()));
        ops::reserve(g, &turn(Requester::User(who)), held, Place::Back).await
    }

    fn entries(data: &MusicData) -> Vec<QueueEntry> {
        data.queues.get(GUILD).entries()
    }

    fn title_of(entry: &QueueEntry) -> String {
        entry.title().unwrap_or_default().to_owned()
    }

    fn titles(data: &MusicData) -> Vec<String> {
        entries(data).iter().map(title_of).collect()
    }

    fn song_titles(songs: &[SavedSong]) -> Vec<String> {
        songs.iter().filter_map(|s| s.metadata().title).collect()
    }

    /// The ids the player has been told to play.
    async fn played(data: &MusicData) -> Vec<Uuid> {
        data.queues.get(GUILD).settled().await;
        fake_player(data)
            .calls()
            .iter()
            .filter_map(|c| match c {
                FakeCall::Play { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    async fn stopped(data: &MusicData) -> bool {
        data.queues.get(GUILD).settled().await;
        fake_player(data)
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Stop(_)))
    }

    /// Ann's `a0` playing, then `b0 a1 a2 b1` as asked, `a2` bought.
    async fn mixed(mode: PlayMode) -> (MusicData, mpsc::Receiver<AuditEvent>, Vec<Uuid>) {
        let (data, mut rx) = server(mode);
        let g = guard(&data).await;
        let mut ids = Vec::new();
        for (who, title) in [
            (ANN, "a0"),
            (BOB, "b0"),
            (ANN, "a1"),
            (ANN, "a2"),
            (BOB, "b1"),
        ] {
            ids.push(add(&g, who, title).await);
        }
        data.queues
            .get(GUILD)
            .set_standing(ids[3], Standing::Bought);
        while rx.try_recv().is_ok() {}
        (data, rx, ids)
    }

    #[tokio::test]
    async fn a_place_with_nothing_to_look_up_again_stays() {
        let (data, _) = server(PlayMode::Linear);
        let g = guard(&data).await;
        add(&g, BOB, "playing").await;
        // A link to a track, with no name to search for.
        let bare =
            QueryType::VideoLink("https://open.spotify.com/track/70LcF31zb1H0PyJoS1Sx1r".into());
        let turn = turn(Requester::User(ANN));
        let place = ops::reserve(&g, &turn, held_of(&bare), Place::Back).await;

        let copied = queue::copy(&g, ANN, true, Playing::Comes).await;
        assert_eq!((copied.songs.len(), copied.stayed), (0, 1));
        let lifted = queue::lift(&g, ANN, Playing::Comes).await;
        assert_eq!((lifted.songs.len(), lifted.stayed), (0, 1));
        assert!(data.queues.get(GUILD).is_pending(place.id()));
        assert_eq!(entries(&data)[1].standing, Standing::Own);
    }

    #[tokio::test]
    async fn lift_takes_the_owners_own_songs_and_leaves_one_that_is_to_finish() {
        for mode in MODES {
            let (data, mut rx, ids) = mixed(mode).await;
            let g = guard(&data).await;
            let lifted = queue::lift(&g, ANN, Playing::Finishes).await;
            assert_eq!(song_titles(&lifted.songs), ["a1"], "{mode}");
            assert_eq!(lifted.songs[0].metadata().source_url, Some(link("a1")));
            assert_eq!((lifted.stayed, lifted.finishing), (0, Some(ids[0])));
            assert_eq!(titles(&data), ["a0", "b0", "a2", "b1"], "{mode}");
            assert_eq!(played(&data).await, [ids[0]], "{mode}");
            assert!(!stopped(&data).await);
            let actions = recorded(&mut rx);
            let [Action::Lift { owner, tracks }] = actions.as_slice() else {
                panic!("{actions:?}");
            };
            assert_eq!((*owner, tracks.len()), (ANN, 1));
            // Nothing left to take, so nothing is said.
            assert!(queue::lift(&g, ANN, Playing::Finishes)
                .await
                .songs
                .is_empty());
            assert!(recorded(&mut rx).is_empty());
            // The playing one, when it comes: the room goes on.
            let lifted = queue::lift(&g, ANN, Playing::Comes).await;
            assert_eq!(song_titles(&lifted.songs), ["a0"], "{mode}");
            assert_eq!(titles(&data), ["b0", "a2", "b1"], "{mode}");
            assert!(stopped(&data).await);
        }
    }

    #[tokio::test]
    async fn lift_takes_songs_in_the_order_they_would_play() {
        let (data, _rx) = server(PlayMode::RoundRobin);
        let g = guard(&data).await;
        add(&g, UserId::new(300), "c0").await;
        add(&g, BOB, "b1").await;
        add(&g, BOB, "b2").await;
        add(&g, ANN, "x").await;
        add(&g, ANN, "y").await;
        // Ann's `x` into Bob's block, in front of `b2`: stored before `y`,
        // and played after it.
        queue::move_track(&g, 2, 3).await;
        assert_eq!(titles(&data), ["c0", "b1", "y", "x", "b2"]);
        let lifted = queue::lift(&g, ANN, Playing::Comes).await;
        assert_eq!(song_titles(&lifted.songs), ["y", "x"]);
        assert_eq!(titles(&data), ["c0", "b1", "b2"]);
    }

    #[tokio::test]
    async fn a_dragged_song_goes_with_whoever_asked_for_it() {
        for mode in MODES {
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            add(&g, BOB, "b0").await;
            add(&g, BOB, "b1").await;
            let a = add(&g, ANN, "a1").await;
            // Into Bob's block, in front of his waiting song.
            queue::move_track(&g, 2, 1).await;
            let q = data.queues.get(GUILD);
            assert_eq!(q.block_of(a), q.block_of(entries(&data)[2].id), "{mode}");
            assert_eq!(
                song_titles(&queue::lift(&g, ANN, Playing::Comes).await.songs),
                ["a1"]
            );
            assert_eq!(titles(&data), ["b0", "b1"]);
            // His playing song and the one waiting.
            let bobs = queue::lift(&g, BOB, Playing::Comes).await;
            assert_eq!(song_titles(&bobs.songs), ["b0", "b1"], "{mode}");
        }
    }

    #[tokio::test]
    async fn a_song_still_loading_is_lifted_and_its_late_lookup_queues_nothing() {
        for mode in MODES {
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            add(&g, BOB, "b0").await;
            let place = hold(&g, ANN, "creep").await;
            let lifted = queue::lift(&g, ANN, Playing::Comes).await;
            drop(g);
            assert!(matches!(
                lifted.songs[0].query(),
                Some(QueryType::Keywords(words)) if words == "creep"
            ));
            let filled = ops::fill(&data, cx_offline().actor, place, track(ANN, "found")).await;
            assert!(matches!(filled, Ok(Filled::Moved)), "{filled:?}");
            assert_eq!(titles(&data), ["b0"], "{mode}");
        }
    }

    #[tokio::test]
    async fn a_loading_front_is_lifted_and_the_next_persons_song_starts() {
        for mode in MODES {
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            let ann = hold(&g, ANN, "first").await;
            let bob = hold(&g, BOB, "second").await;
            assert_eq!(played(&data).await, Vec::<Uuid>::new());
            assert_eq!(
                queue::lift(&g, ANN, Playing::Comes).await.songs.len(),
                1,
                "{mode}"
            );
            assert_eq!(entries(&data).len(), 1);
            drop(g);
            let id = bob.id();
            let filled = ops::fill(&data, cx_offline().actor, bob, track(BOB, "second")).await;
            assert!(matches!(filled, Ok(Filled::Queued(_))), "{filled:?}");
            assert_eq!(played(&data).await, [id], "{mode}");
            drop(ann);
            assert_eq!(titles(&data), ["second"]);
        }
    }

    #[tokio::test]
    async fn a_loading_front_of_a_list_is_lifted_and_a_ready_song_starts() {
        for mode in MODES {
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            let held = [QueryType::Keywords("one".into())]
                .iter()
                .map(held_of)
                .collect::<Vec<_>>();
            let _list = ops::reserve_many(
                &g,
                &turn(Requester::User(ANN)),
                "l".into(),
                held,
                Place::Back,
            )
            .await;
            let b = add(&g, BOB, "b0").await;
            // A ready song takes the front from a loading one of another block.
            assert_eq!(played(&data).await, [b], "{mode}");
            assert_eq!(queue::lift(&g, ANN, Playing::Comes).await.songs.len(), 1);
            assert_eq!(titles(&data), ["b0"]);
        }
    }

    #[tokio::test]
    async fn what_has_no_lasting_link_stays() {
        let (data, _rx) = server(PlayMode::Linear);
        let g = guard(&data).await;
        add(&g, BOB, "b0").await;
        let upload = "https://cdn.discordapp.com/attachments/1/2/a.mp3";
        let source = PlaySource::direct(upload);
        queue::enqueue_track_back(
            &g,
            &turn(Requester::User(ANN)),
            new_track(source, Some(titled("up")), Some(ANN)),
        )
        .await;
        let node = PlaySource {
            link: PlayLink::Lavalink(link("gated")),
            warm: None,
        };
        queue::enqueue_track_back(
            &g,
            &turn(Requester::User(ANN)),
            new_track(node, Some(titled("gated")), Some(ANN)),
        )
        .await;
        // Nothing is known of what was asked for.
        let _place = ops::reserve(&g, &turn(Requester::User(ANN)), "?".into(), Place::Back).await;
        let lifted = queue::lift(&g, ANN, Playing::Comes).await;
        assert_eq!(lifted.stayed, 2);
        assert_eq!(song_titles(&lifted.songs), ["gated"]);
        assert_eq!(lifted.songs[0].metadata().source_url, Some(link("gated")));
        assert_eq!(titles(&data), ["b0", "up", "?"]);
    }

    #[tokio::test]
    async fn the_lifted_owners_block_is_forgotten_and_turns_pass_on() {
        let (data, _rx) = server(PlayMode::RoundRobin);
        let g = guard(&data).await;
        let cat = UserId::new(300);
        for title in ["a0", "a1"] {
            add(&g, ANN, title).await;
        }
        for title in ["b0", "b1"] {
            add(&g, BOB, title).await;
        }
        add(&g, cat, "c0").await;
        let _ = queue::lift(&g, BOB, Playing::Comes).await;
        assert_eq!(titles(&data), ["a0", "c0", "a1"]);
        let blocks = data.queues.get(GUILD).blocks();
        assert!(blocks.iter().all(|b| b.owner != Requester::User(BOB)));
        // Bob comes back, and gets a turn again.
        add(&g, BOB, "b2").await;
        assert_eq!(titles(&data), ["a0", "c0", "b2", "a1"]);
    }

    #[tokio::test]
    async fn copy_marks_the_songs_and_leaves_them_where_they_are() {
        for mode in MODES {
            let (data, mut rx, ids) = mixed(mode).await;
            let before = titles(&data);
            let g = guard(&data).await;
            let place = hold(&g, ANN, "later").await;
            recorded(&mut rx);
            let copied = queue::copy(&g, ANN, false, Playing::Comes).await;
            assert_eq!(song_titles(&copied.songs), ["a0", "a1", "later"], "{mode}");
            assert_eq!(titles(&data)[..5], before[..], "{mode}");
            let image = Standing::Image { locked: false };
            let standing = |data: &MusicData, id| {
                entries(data)
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| (e.standing, e.pending))
            };
            assert_eq!(standing(&data, ids[0]), Some((image, false)));
            assert_eq!(standing(&data, ids[2]), Some((image, false)));
            assert_eq!(standing(&data, ids[3]), Some((Standing::Bought, false)));
            assert_eq!(standing(&data, ids[1]), Some((Standing::Own, false)));
            assert_eq!(standing(&data, place.id()), Some((image, true)));
            assert!(matches!(
                recorded(&mut rx).as_slice(),
                [Action::Image { locked: false, tracks, .. }] if tracks.len() == 3
            ));
            assert_eq!(played(&data).await, [ids[0]]);
            assert!(!stopped(&data).await);

            // More songs, and the newer lock holds for all of the image.
            let more = add(&g, ANN, "a3").await;
            let copied = queue::copy(&g, ANN, true, Playing::Comes).await;
            assert_eq!(song_titles(&copied.songs), ["a3"], "{mode}");
            let locked = Standing::Image { locked: true };
            for id in [ids[2], place.id(), more] {
                assert_eq!(standing(&data, id).map(|s| s.0), Some(locked), "{mode}");
            }
            assert!(queue::lift(&g, ANN, Playing::Comes).await.songs.is_empty());

            // A loading copy resolves where it is, and is still the image's.
            drop(g);
            let id = place.id();
            let filled = ops::fill(&data, cx_offline().actor, place, track(ANN, "later")).await;
            assert!(matches!(filled, Ok(Filled::Queued(_))), "{filled:?}");
            assert_eq!(standing(&data, id), Some((locked, false)));
        }
    }

    #[tokio::test]
    async fn end_image_removes_the_waiting_image_and_nothing_else() {
        for mode in MODES {
            let (data, mut rx, ids) = mixed(mode).await;
            let g = guard(&data).await;
            let place = hold(&g, ANN, "later").await;
            let _ = queue::copy(&g, ANN, true, Playing::Comes).await;
            let _ = queue::copy(&g, BOB, true, Playing::Comes).await;
            // The playing song is part of it too, and plays on.
            data.queues
                .get(GUILD)
                .set_standing(ids[0], Standing::Image { locked: true });
            recorded(&mut rx);
            assert_eq!(queue::end_image(&g, ANN).await, 2, "{mode}");
            assert_eq!(titles(&data), ["a0", "b0", "a2", "b1"], "{mode}");
            assert!(matches!(
                recorded(&mut rx).as_slice(),
                [Action::EndImage { tracks, .. }] if tracks.len() == 2
            ));
            assert_eq!(queue::end_image(&g, ANN).await, 0);
            assert!(recorded(&mut rx).is_empty());
            assert_eq!(played(&data).await, [ids[0]]);
            assert!(!stopped(&data).await);
            drop(g);
            let filled = ops::fill(&data, cx_offline().actor, place, track(ANN, "later")).await;
            assert!(matches!(filled, Ok(Filled::Gone)), "{filled:?}");
        }
    }

    #[tokio::test]
    async fn taking_the_prepared_song_prepares_the_one_that_is_next_now() {
        for end in [false, true] {
            let (data, _rx) = server(PlayMode::Linear);
            let g = guard(&data).await;
            add(&g, BOB, "playing").await;
            add(&g, ANN, "a1").await;
            let b = add(&g, BOB, "b1").await;
            if end {
                let _ = queue::copy(&g, ANN, false, Playing::Comes).await;
            }
            data.queues.get(GUILD).settled().await;
            fake_player(&data).clear_calls();
            if end {
                assert_eq!(queue::end_image(&g, ANN).await, 1);
            } else {
                assert_eq!(queue::lift(&g, ANN, Playing::Comes).await.songs.len(), 1);
            }
            data.queues.get(GUILD).settled().await;
            assert_eq!(
                fake_player(&data).calls(),
                [FakeCall::ForgetPrepared, FakeCall::Prepare { id: b }],
                "end: {end}"
            );
        }
    }

    #[tokio::test]
    async fn a_loose_image_is_moved_removed_and_shuffled_like_any_song() {
        for mode in MODES {
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            add(&g, BOB, "playing").await;
            queue::put_down(
                &g,
                &turn(Requester::User(ANN)),
                "l",
                &linked(&["a1", "a2", "a3"]),
            )
            .await;
            let _ = queue::copy(&g, ANN, false, Playing::Comes).await;
            let ids: Vec<Uuid> = entries(&data).iter().map(|e| e.id).collect();
            let mut orders = std::collections::HashSet::new();
            for _ in 0..200 {
                queue::shuffle_behind_current(&g).await;
                orders.insert(titles(&data));
            }
            assert_eq!(orders.len(), 6, "{mode}");
            assert!(ops::move_on(&g, Target::Id(ids[3]), 0).await.is_ok());
            assert_eq!(entries(&data)[1].id, ids[3], "{mode}");
            assert!(ops::remove_on(&g, Target::Id(ids[3])).await.is_ok());
            assert!(ops::remove_on(&g, Target::Range(1, 2)).await.is_ok());
            assert_eq!(titles(&data), ["playing"], "{mode}");
        }
    }

    #[tokio::test]
    async fn copy_counts_what_it_cannot_keep_and_leaves_it_theirs() {
        let (data, _rx) = server(PlayMode::Linear);
        let g = guard(&data).await;
        add(&g, BOB, "b0").await;
        let source = PlaySource::direct("https://cdn.discordapp.com/attachments/1/2/a.mp3");
        queue::enqueue_track_back(
            &g,
            &turn(Requester::User(ANN)),
            new_track(source, Some(titled("up")), Some(ANN)),
        )
        .await;
        add(&g, ANN, "a1").await;
        let copied = queue::copy(&g, ANN, true, Playing::Comes).await;
        assert_eq!(
            (song_titles(&copied.songs), copied.stayed),
            (vec!["a1".to_owned()], 1)
        );
        let standings: Vec<Standing> = entries(&data).iter().map(|e| e.standing).collect();
        let locked = Standing::Image { locked: true };
        assert_eq!(standings, [Standing::Own, Standing::Own, locked]);
    }

    #[tokio::test]
    async fn relocking_an_image_reaches_the_song_that_is_playing() {
        let (data, mut rx) = server(PlayMode::Linear);
        let g = guard(&data).await;
        let a = add(&g, ANN, "a0").await;
        data.queues
            .get(GUILD)
            .set_standing(a, Standing::Image { locked: false });
        recorded(&mut rx);
        assert!(queue::copy(&g, ANN, true, Playing::Comes)
            .await
            .songs
            .is_empty());
        assert_eq!(entries(&data)[0].standing, Standing::Image { locked: true });
        assert!(matches!(
            recorded(&mut rx).as_slice(),
            [Action::Image { locked: true, tracks, .. }] if tracks.len() == 1
        ));
    }

    /// Songs with a link and a title, which go in ready.
    fn linked(titles: &[&str]) -> Vec<SavedSong> {
        titles
            .iter()
            .filter_map(|t| {
                SavedSong::from_playing(&AuxMetadata {
                    source_url: Some(link(t)),
                    ..titled(t)
                })
            })
            .collect()
    }

    /// A read link, typed words and a named song.
    fn saved() -> Vec<SavedSong> {
        let linked = SavedSong::from_playing(&AuxMetadata {
            source_url: Some("https://youtu.be/abc".into()),
            title: Some("linked".into()),
            ..AuxMetadata::default()
        });
        [
            linked,
            SavedSong::of_asked(&QueryType::Keywords("typed words".into())),
            Some(SavedSong::from_hint(&Hint {
                title: "Creep".into(),
                artists: vec!["Radiohead".into()],
                ..Hint::default()
            })),
            SavedSong::of_asked(&QueryType::VideoLink("https://youtu.be/def".into())),
            Some(SavedSong::default()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    #[tokio::test]
    async fn put_down_is_one_block_at_the_back_in_order() {
        for mode in MODES {
            let (data, mut rx) = server(mode);
            let g = guard(&data).await;
            let b = add(&g, BOB, "b0").await;
            add(&g, BOB, "b1").await;
            recorded(&mut rx);
            let put =
                queue::put_down(&g, &turn(Requester::User(ANN)), "Ann's queue", &saved()).await;
            assert_eq!(put.ready, 1, "{mode}");
            let queries: Vec<&QueryType> = put.loading.iter().map(|(_, q)| q).collect();
            assert!(
                matches!(
                    queries.as_slice(),
                    [QueryType::Keywords(words), QueryType::Song(_), QueryType::VideoLink(_)]
                        if words == "typed words"
                ),
                "{queries:?}"
            );
            let q = data.queues.get(GUILD);
            let block = q
                .blocks()
                .into_iter()
                .find(|b| b.label == "Ann's queue")
                .unwrap();
            assert_eq!(block.owner, Requester::User(ANN));
            assert!(!block.loading);
            assert_eq!(block.remaining.len(), 4);
            let mine: Vec<QueueEntry> = entries(&data)
                .into_iter()
                .filter(|e| block.remaining.contains(&e.id))
                .collect();
            let shown: Vec<(String, bool)> =
                mine.iter().map(|e| (title_of(e), e.pending)).collect();
            let want = [
                ("linked", false),
                ("typed words", true),
                ("Radiohead - Creep", true),
                ("https://youtu.be/def", true),
            ];
            assert_eq!(shown, want.map(|(t, p)| (t.to_owned(), p)), "{mode}");
            assert!(mine
                .iter()
                .all(|e| e.standing == Standing::Own && e.requester_id() == Some(ANN)));
            // In the block's order behind Bob's in linear; in turn otherwise.
            let want: &[&str] = match mode {
                PlayMode::Linear => &["b0", "b1", "linked"],
                PlayMode::RoundRobin => &["b0", "linked", "b1"],
            };
            assert_eq!(&titles(&data)[..3], want);
            assert!(matches!(
                recorded(&mut rx).as_slice(),
                [Action::PutDown { owner, tracks }] if *owner == ANN && tracks.len() == 4
            ));
            assert_eq!(played(&data).await, [b]);
            // Lifting it again takes what was put down, loading or not.
            assert_eq!(queue::lift(&g, ANN, Playing::Comes).await.songs.len(), 4);
        }
    }

    #[tokio::test]
    async fn put_down_in_an_empty_queue_starts_its_first_song_when_it_can() {
        for mode in MODES {
            let (data, mut rx) = server(mode);
            let g = guard(&data).await;
            let put = queue::put_down(&g, &turn(Requester::User(ANN)), "l", &[]).await;
            assert_eq!((put.ready, put.loading.len()), (0, 0));
            assert!(data.queues.get(GUILD).blocks().is_empty());
            assert!(recorded(&mut rx).is_empty());

            queue::put_down(&g, &turn(Requester::User(ANN)), "l", &saved()[..1]).await;
            assert_eq!(played(&data).await, [entries(&data)[0].id], "{mode}");

            // A later song of a list does not start ahead of its first.
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            let songs = [saved()[1].clone(), saved()[0].clone()];
            let mut put = queue::put_down(&g, &turn(Requester::User(ANN)), "l", &songs).await;
            assert_eq!(played(&data).await, Vec::<Uuid>::new(), "{mode}");
            drop(g);
            let (place, _) = put.loading.remove(0);
            let id = place.id();
            let filled = ops::fill(&data, cx_offline().actor, place, track(ANN, "x")).await;
            assert!(matches!(filled, Ok(Filled::Queued(_))), "{filled:?}");
            assert_eq!(played(&data).await, [id], "{mode}");
        }
    }

    /// Bob's `b0` playing, `b1 b2 b3` free and `a1 a2` locked among them.
    async fn with_locked(mode: PlayMode) -> (MusicData, Vec<Uuid>) {
        let (data, _rx) = server(mode);
        let g = guard(&data).await;
        let mut ids = Vec::new();
        for (who, title) in [
            (BOB, "b0"),
            (BOB, "b1"),
            (ANN, "a1"),
            (BOB, "b2"),
            (ANN, "a2"),
            (BOB, "b3"),
        ] {
            ids.push(add(&g, who, title).await);
        }
        let _ = queue::copy(&g, ANN, true, Playing::Comes).await;
        (data, ids)
    }

    #[tokio::test]
    async fn a_locked_song_is_neither_removed_nor_moved() {
        for mode in MODES {
            let (data, ids) = with_locked(mode).await;
            let g = guard(&data).await;
            let order = titles(&data);
            let at = |t: &str| order.iter().position(|x| x == t).unwrap();
            let refused = |r: Result<(), OpRefused>| {
                assert!(
                    matches!(r, Err(OpRefused::Locked { owner: Some(o), name: None }) if o == ANN),
                    "{mode}: {r:?}"
                );
            };
            for target in [
                Target::Index(at("a1")),
                Target::Range(1, 5),
                Target::Id(ids[2]),
            ] {
                refused(ops::remove_on(&g, target).await.map(drop));
            }
            refused(ops::move_on(&g, Target::Index(at("a1")), 5).await.map(drop));
            refused(ops::move_on(&g, Target::Id(ids[4]), 0).await.map(drop));
            assert_eq!(titles(&data), order, "{mode}: nothing changed");
            // A free song still moves and goes.
            assert!(ops::move_on(&g, Target::Id(ids[5]), 0).await.is_ok());
            assert!(ops::remove_on(&g, Target::Id(ids[1])).await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_shuffle_leaves_locked_songs_where_they_are() {
        for mode in MODES {
            // One block, so round robin has something to shuffle too.
            let (data, _rx) = server(mode);
            let g = guard(&data).await;
            let first = add(&g, BOB, "b0").await;
            queue::put_down(
                &g,
                &turn(Requester::User(BOB)),
                "l",
                &linked(&["b1", "a1", "b2", "a2", "b3"]),
            )
            .await;
            let q = data.queues.get(GUILD);
            for at in [2, 4] {
                q.set_standing(q.stored()[at].id, Standing::Image { locked: true });
            }
            let places = |q: &crate::music::guild_queue::GuildQueue| {
                let stored = q.stored();
                (stored[2].id, stored[4].id)
            };
            let held = places(&q);
            let mut orders = std::collections::HashSet::new();
            for _ in 0..200 {
                queue::shuffle_behind_current(&g).await;
                assert_eq!(places(&q), held, "{mode}");
                let stored: Vec<Uuid> = q.stored().iter().map(|e| e.id).collect();
                assert_eq!(stored[0], first);
                orders.insert(stored);
            }
            assert_eq!(orders.len(), 6, "{mode}: the three free songs");
        }
    }

    #[tokio::test]
    async fn a_locked_song_is_still_skipped() {
        let (data, _ids) = with_locked(PlayMode::Linear).await;
        let g = guard(&data).await;
        queue::move_track(&g, 2, 1).await;
        queue::force_skip_top_track(&g).await.unwrap();
        assert_eq!(titles(&data)[0], "a1");
        queue::force_skip_top_track(&g).await.unwrap();
        assert!(!titles(&data).contains(&"a1".to_owned()));
    }

    #[tokio::test]
    async fn a_songs_place_goes_down_with_it_and_comes_up_again() {
        let (data, _rx) = server(PlayMode::Linear);
        let g = guard(&data).await;
        add(&g, BOB, "playing").await;
        let at = Some(std::time::Duration::from_secs(70));
        let song = |link: Option<String>, title: &str| SavedSong {
            link,
            title: Some(title.to_owned()),
            at,
            ..SavedSong::default()
        };
        let songs = [song(Some(link("ready")), "ready"), song(None, "words")];
        let turn = turn(Requester::User(ANN));
        let put = queue::put_down(&g, &turn, "l", &songs).await;
        assert_eq!((put.ready, put.loading.len()), (1, 1));
        let places: Vec<_> = entries(&data).iter().map(|e| e.start_at).collect();
        assert_eq!(places, [None, at, at]);
        let lifted = queue::lift(&g, ANN, Playing::Comes).await;
        let places: Vec<_> = lifted.songs.iter().map(|s| s.at).collect();
        assert_eq!(places, [at, at]);
    }

    #[tokio::test]
    async fn a_place_past_the_songs_end_is_dropped() {
        let (data, _rx) = server(PlayMode::Linear);
        let g = guard(&data).await;
        add(&g, BOB, "playing").await;
        let song = |title: &str, at: u64| SavedSong {
            link: Some(link(title)),
            title: Some(title.to_owned()),
            duration: Some(std::time::Duration::from_secs(60)),
            at: Some(std::time::Duration::from_secs(at)),
            ..SavedSong::default()
        };
        let songs = [song("inside", 59), song("end", 60), song("past", 61)];
        queue::put_down(&g, &turn(Requester::User(ANN)), "l", &songs).await;
        let places: Vec<_> = entries(&data).iter().map(|e| e.start_at).collect();
        let inside = Some(std::time::Duration::from_secs(59));
        assert_eq!(places, [None, inside, None, None]);
    }
}
