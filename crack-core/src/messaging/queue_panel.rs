//! The queue message as a per-server panel: one tracked message per server,
//! edited in place, whose buttons carry their intent in their ids and are
//! answered by one global handler (see `handlers/serenity.rs`), the way the
//! now-playing status and its `np:` buttons are.

use crate::messaging::interface::{create_queue_btns, create_queue_embed};
use crate::messaging::panel::{self, Edited, Tracked};
use crate::messaging::queue_summary::create_collapsed_queue_embed;
use crate::messaging::render::Rendered;
use crate::messaging::transport::{DiscordPress, Press, Transport};
use crate::utils::calculate_num_pages;
use crate::Data;
use crack_music::music::view::QueueEntry;
use crack_types::QueueForm;
use serenity::all::{ComponentInteraction, GuildId};
use std::cmp::min;
use std::sync::Arc;
use std::time::Duration;

/// Every queue button id starts with this.
pub const Q_PREFIX: &str = "q:";

const WHAT: &str = "queue panel";

/// What a queue button asks for. Page-carrying variants hold the zero-based
/// page the press should lead to (or, for the form toggles, stay on).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePress {
    First,
    Prev(usize),
    Next(usize),
    Last,
    Collapse(usize),
    Expand(usize),
}

impl QueuePress {
    /// The button id for this press.
    #[must_use]
    pub fn id(self) -> String {
        match self {
            Self::First => format!("{Q_PREFIX}first"),
            Self::Prev(page) => format!("{Q_PREFIX}prev:{page}"),
            Self::Next(page) => format!("{Q_PREFIX}next:{page}"),
            Self::Last => format!("{Q_PREFIX}last"),
            Self::Collapse(page) => format!("{Q_PREFIX}collapse:{page}"),
            Self::Expand(page) => format!("{Q_PREFIX}expand:{page}"),
        }
    }

    /// The press an id stands for; `None` for anything that is not exactly
    /// one of ours.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        let rest = id.strip_prefix(Q_PREFIX)?;
        let (kind, arg) = match rest.split_once(':') {
            Some((kind, arg)) => (kind, Some(arg)),
            None => (rest, None),
        };
        // Digits only: `usize::from_str` would also take a leading `+`.
        let page_of = |arg: Option<&str>| {
            arg.filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|p| p.parse::<usize>().ok())
        };
        match (kind, arg) {
            ("first", None) => Some(Self::First),
            ("last", None) => Some(Self::Last),
            ("prev", p) => page_of(p).map(Self::Prev),
            ("next", p) => page_of(p).map(Self::Next),
            ("collapse", p) => page_of(p).map(Self::Collapse),
            ("expand", p) => page_of(p).map(Self::Expand),
            _ => None,
        }
    }
}

/// What a queue message shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct View {
    pub page: usize,
    pub form: QueueForm,
}

/// Where `press` leads from `view`, clamped to `num_pages` (>= 1). Paging
/// changes the page only and the toggle the form only, so expanding returns to
/// the page the message was on.
#[must_use]
pub fn after(press: QueuePress, view: View, num_pages: usize) -> View {
    let last = num_pages.saturating_sub(1);
    let at = |page: usize| min(page, last);
    match press {
        QueuePress::First => View { page: 0, ..view },
        QueuePress::Prev(page) | QueuePress::Next(page) => View {
            page: at(page),
            ..view
        },
        QueuePress::Last => View { page: last, ..view },
        QueuePress::Collapse(page) => View {
            page: at(page),
            form: QueueForm::Collapsed,
        },
        QueuePress::Expand(page) => View {
            page: at(page),
            form: QueueForm::Full,
        },
    }
}

/// One server's queue panel.
///
/// 🔑 The flags are only decided under the slot's mutex, which is never held
/// across a Discord call. Each redraw that goes in flight takes a fresh
/// generation, so a guard can only ever release the flag it set itself.
#[derive(Debug, Default)]
pub struct QueueSlot {
    /// The queue message, once there is one.
    pub message: Option<Tracked>,
    pub view: View,
    /// The generation of the redraw editing the message now, if any.
    in_flight: Option<u64>,
    /// Something asked for a redraw while one was in flight.
    dirty: bool,
    /// The last generation handed out.
    generation: u64,
    /// The redraw task of the latest claim; tests wait on it.
    task: Option<tokio::task::JoinHandle<()>>,
}

impl crate::Data {
    /// The guild's queue slot, created on first use.
    ///
    /// 🪤 The `.clone()` matters: a dashmap reference held across the caller's
    /// `.lock().await` deadlocks the shard (see `lease.rs::lock_queue`).
    pub fn queue_panel(&self, guild: GuildId) -> Arc<tokio::sync::Mutex<QueueSlot>> {
        self.queue_panels
            .entry(guild)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(QueueSlot::default())))
            .clone()
    }
}

/// The queue message for `view`, and `view` with its page clamped to the queue
/// as it is now. Reads the guild's blocks and the playback position only for
/// the collapsed form, and holds no lock.
pub async fn render(
    data: &Data,
    guild: GuildId,
    entries: &[QueueEntry],
    view: View,
) -> (Rendered, View) {
    let num_pages = calculate_num_pages(entries);
    let view = View {
        page: min(view.page, num_pages - 1),
        ..view
    };
    let card = match view.form {
        QueueForm::Full => create_queue_embed(entries, view.page).await,
        QueueForm::Collapsed => {
            // 🪤 `data.queue` would make a queue for a guild that has none.
            let queue = data.queues.existing(guild);
            // The position of the snapshot's current track, not of whichever
            // track is current by now.
            let position = match (&queue, entries.first()) {
                (Some(queue), Some(current)) => queue.playback_of(current.id).await,
                _ => None,
            }
            .map_or(Duration::ZERO, |playback| playback.position);
            let blocks = queue.map(|queue| queue.blocks()).unwrap_or_default();
            create_collapsed_queue_embed(entries, &blocks, position)
        },
    };
    (
        Rendered::card(card).with_rows(create_queue_btns(view.form, view.page, num_pages)),
        view,
    )
}

/// Make `message` (already posted, showing `view`) the server's queue message,
/// and delete the one it replaces.
pub async fn adopt(
    data: &Data,
    transport: &dyn Transport,
    guild: GuildId,
    message: Tracked,
    view: View,
) {
    let replaced = {
        let slot = data.queue_panel(guild);
        let mut slot = slot.lock().await;
        let replaced = slot.message.replace(message);
        slot.view = view;
        // A redraw in flight is editing the old message: have it look again.
        if slot.in_flight.is_some() {
            slot.dirty = true;
        }
        replaced
    };
    if let Some(old) = replaced.filter(|old| *old != message) {
        panel::remove(transport, old, WHAT).await;
    }
}

/// Releases a redraw task's claim on `in_flight` if the task dies before it
/// could (a panic, or the runtime dropping it).
///
/// 🔑 A task that ends normally clears the flag itself, under the lock, and
/// disarms this. Either way only the claim of its own generation is cleared,
/// so a stale guard can never free a newer redraw's.
struct InFlight {
    slot: Arc<tokio::sync::Mutex<QueueSlot>>,
    generation: u64,
    armed: bool,
}

impl InFlight {
    fn release(slot: &mut QueueSlot, generation: u64) {
        if slot.in_flight == Some(generation) {
            slot.in_flight = None;
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut slot) = self.slot.try_lock() {
            Self::release(&mut slot, self.generation);
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            // Locked right now, and only ever briefly: release on a short task.
            let (slot, generation) = (self.slot.clone(), self.generation);
            rt.spawn(async move {
                Self::release(&mut *slot.lock().await, generation);
            });
        }
    }
}

/// Ask for the server's queue message to be brought up to date in place. No
/// message tracked: nothing.
///
/// 🔑 This never waits on Discord. It either claims the server's redraw (and
/// starts a task that does the drawing) or folds the request into the task
/// already running, and returns. The task draws, and runs once more whenever
/// a request came in during a pass, so a request is always drawn by a pass
/// that starts after it, from the queue as it is by then. At most one edit is
/// in flight per server. A request folded into a task that dies is not lost to
/// a stuck flag: the claim is released, and the next call starts afresh.
pub async fn redraw(data: &Data, transport: Arc<dyn Transport>, guild: GuildId) {
    let slot = data.queue_panel(guild);
    let mut locked = slot.lock().await;
    let Some(at) = locked.message else { return };
    if locked.in_flight.is_some() {
        locked.dirty = true;
        return;
    }
    locked.generation += 1;
    let generation = locked.generation;
    locked.in_flight = Some(generation);
    locked.dirty = false;
    let view = locked.view;
    let guard = InFlight {
        slot: slot.clone(),
        generation,
        armed: true,
    };
    // Spawned under the lock, so the claim and its handle go together; the
    // task's first act is to wait for the lock.
    locked.task = Some(tokio::spawn(draw_until_idle(
        data.clone(),
        transport,
        guild,
        slot.clone(),
        at,
        view,
        guard,
    )));
}

/// The task a claim starts: draw, then draw again while requests keep coming.
async fn draw_until_idle(
    data: Data,
    transport: Arc<dyn Transport>,
    guild: GuildId,
    slot: Arc<tokio::sync::Mutex<QueueSlot>>,
    mut at: Tracked,
    mut view: View,
    mut guard: InFlight,
) {
    loop {
        // 🔑 The queue is read before the lock, and the lock is not held
        // across the render or the edit.
        let entries = existing_entries(&data, guild);
        let (out, drawn) = render(&data, guild, &entries, view).await;
        let edited = panel::edit(&*transport, at, out, WHAT).await;
        let mut slot = slot.lock().await;
        if slot.message == Some(at) {
            match edited {
                Edited::Done => {
                    // Keep the clamped page, unless a press chose another view meanwhile.
                    if slot.view == view {
                        slot.view = drawn;
                    }
                },
                // Deleted by hand or `/clean`: no queue message until `/queue`.
                Edited::Gone => slot.message = None,
                Edited::Failed => {},
            }
        }
        let tracked = slot.message;
        match tracked {
            Some(next) if std::mem::take(&mut slot.dirty) => {
                at = next;
                view = slot.view;
            },
            _ => {
                InFlight::release(&mut slot, guard.generation);
                guard.armed = false;
                return;
            },
        }
    }
}

/// Wait for the guild's redraw task to end: deterministic, no sleeping. Loops,
/// because a claim may follow the one just awaited.
#[cfg(test)]
pub(crate) async fn wait_idle(data: &Data, guild: GuildId) {
    loop {
        let task = data.queue_panel(guild).lock().await.task.take();
        match task {
            Some(task) => {
                let _ = task.await;
            },
            None => return,
        }
    }
}

/// The guild's queue entries, without making a queue for a guild that has none.
fn existing_entries(data: &Data, guild: GuildId) -> Vec<QueueEntry> {
    data.queues
        .existing(guild)
        .map(|queue| queue.entries())
        .unwrap_or_default()
}

/// Answer a `q:` press on `pressed`: what to show there, having updated or
/// adopted the slot. `None`: not a queue id.
///
/// A press on the queue message moves its view. With no queue message (after a
/// restart) the pressed message becomes it. With a different one, the pressed
/// message is updated that once and the slot is left alone.
pub async fn press(data: &Data, guild: GuildId, pressed: Tracked, id: &str) -> Option<Rendered> {
    let press = QueuePress::parse(id)?;
    let entries = existing_entries(data, guild);
    let num_pages = calculate_num_pages(&entries);
    let view = {
        let slot = data.queue_panel(guild);
        let mut slot = slot.lock().await;
        match slot.message {
            Some(current) if current == pressed => {
                let view = after(press, slot.view, num_pages);
                slot.view = view;
                // A redraw in flight picks the new view up on its trailing pass.
                if slot.in_flight.is_some() {
                    slot.dirty = true;
                }
                view
            },
            // Only the full form has paging buttons, and the toggles say the
            // form they lead to.
            other => {
                let view = after(press, View::default(), num_pages);
                if other.is_none() {
                    slot.message = Some(pressed);
                    slot.view = view;
                }
                view
            },
        }
    };
    let (out, drawn) = render(data, guild, &entries, view).await;
    {
        let slot = data.queue_panel(guild);
        let mut slot = slot.lock().await;
        if slot.message == Some(pressed) && slot.view == view {
            slot.view = drawn;
        }
    }
    Some(out)
}

/// [`handle`] without Discord: answer `via` with the pressed message's new look.
pub(crate) async fn answer(
    data: &Data,
    via: &dyn Press,
    guild: GuildId,
    pressed: Tracked,
    id: &str,
) {
    match press(data, guild, pressed, id).await {
        Some(out) => {
            if let Err(err) = via.update(out).await {
                tracing::warn!("{WHAT}: could not answer a press in {guild}: {err:?}");
            }
        },
        None => {
            tracing::warn!("{WHAT}: press with an unusable id {id:?}");
            if let Err(err) = via.acknowledge().await {
                tracing::warn!("{WHAT}: could not acknowledge {id:?}: {err:?}");
            }
        },
    }
}

/// The gateway entry for `q:` presses: answers with an update of the pressed
/// message.
pub async fn handle(data: &Data, ctx: &serenity::all::Context, i: &ComponentInteraction) {
    let via = DiscordPress {
        http: &ctx.http,
        interaction: i,
    };
    let Some(guild) = i.guild_id else {
        // A stale message outside a server: close the interaction quietly.
        if let Err(err) = via.acknowledge().await {
            tracing::warn!("{WHAT}: could not acknowledge a press outside a server: {err:?}");
        }
        return;
    };
    let pressed = Tracked {
        channel: i.channel_id,
        id: i.message.id,
    };
    answer(data, &via, guild, pressed, &i.data.custom_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messaging::test_support::{FakePress, FakeTransport, Op, PressOp};
    use crate::messaging::transport::TransportError;
    use crack_model::Row;
    use serenity::all::{GenericChannelId, MessageId};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::music::ops::test_support::{queue_on, GUILD};

    const ALL: [QueuePress; 8] = [
        QueuePress::First,
        QueuePress::Prev(0),
        QueuePress::Prev(7),
        QueuePress::Next(3),
        QueuePress::Last,
        QueuePress::Collapse(0),
        QueuePress::Collapse(12),
        QueuePress::Expand(4),
    ];

    fn ch(id: u64) -> GenericChannelId {
        GenericChannelId::new(id)
    }

    fn tracked(id: u64) -> Tracked {
        Tracked {
            channel: ch(5),
            id: MessageId::new(id),
        }
    }

    fn view(page: usize, form: QueueForm) -> View {
        View { page, form }
    }

    fn button_ids(rendered: &Rendered) -> Vec<String> {
        rendered
            .rows
            .iter()
            .flat_map(|row| match row {
                Row::Buttons(buttons) => buttons.iter().map(|b| b.id.clone()).collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    async fn data_with_queue(n: usize) -> Data {
        let data = Data(Arc::new(crate::DataInner::default()));
        queue_on(&data.music_data(), n).await;
        data
    }

    async fn track(data: &Data, at: Tracked, v: View) {
        let slot = data.queue_panel(GUILD);
        let mut slot = slot.lock().await;
        slot.message = Some(at);
        slot.view = v;
    }

    async fn slot_of(data: &Data) -> (Option<Tracked>, View) {
        let slot = data.queue_panel(GUILD);
        let slot = slot.lock().await;
        (slot.message, slot.view)
    }

    // ---- ids ----

    #[test]
    fn every_press_round_trips_through_its_id() {
        for press in ALL {
            assert_eq!(QueuePress::parse(&press.id()), Some(press), "{press:?}");
        }
        assert_eq!(QueuePress::First.id(), "q:first");
        assert_eq!(QueuePress::Prev(2).id(), "q:prev:2");
        assert_eq!(QueuePress::Next(4).id(), "q:next:4");
        assert_eq!(QueuePress::Last.id(), "q:last");
        assert_eq!(QueuePress::Collapse(1).id(), "q:collapse:1");
        assert_eq!(QueuePress::Expand(0).id(), "q:expand:0");
    }

    #[test]
    fn malformed_ids_are_not_presses() {
        for bad in [
            "",
            "q:",
            "q:prev:",
            "q:prev",
            "q:prev:x",
            "q:prev:+1",
            "q:prev:-1",
            "q:prev:1:2",
            "q:first:1",
            "q:last:0",
            "q:next:99999999999999999999",
            "q:bogus",
            "np:skip",
            "<<",
            "collapse",
        ] {
            assert_eq!(QueuePress::parse(bad), None, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn ids_within_a_rendered_message_are_distinct() {
        let data = data_with_queue(25).await;
        let entries = data.queue(GUILD).entries();
        let last = calculate_num_pages(&entries) - 1;
        for page in [0, 1, last] {
            for form in [QueueForm::Full, QueueForm::Collapsed] {
                let (out, _) = render(&data, GUILD, &entries, view(page, form)).await;
                let ids = button_ids(&out);
                let mut unique = ids.clone();
                unique.sort();
                unique.dedup();
                assert_eq!(ids.len(), unique.len(), "{ids:?}");
                assert!(ids.iter().all(|id| QueuePress::parse(id).is_some()));
            }
        }
    }

    // ---- after ----

    #[test]
    fn after_moves_the_page_or_the_form_and_clamps() {
        let at = view(2, QueueForm::Full);
        assert_eq!(after(QueuePress::First, at, 5), view(0, QueueForm::Full));
        assert_eq!(after(QueuePress::Prev(1), at, 5), view(1, QueueForm::Full));
        assert_eq!(after(QueuePress::Next(3), at, 5), view(3, QueueForm::Full));
        assert_eq!(after(QueuePress::Last, at, 5), view(4, QueueForm::Full));
        assert_eq!(
            after(QueuePress::Collapse(2), at, 5),
            view(2, QueueForm::Collapsed)
        );
        assert_eq!(
            after(QueuePress::Expand(2), view(2, QueueForm::Collapsed), 5),
            view(2, QueueForm::Full)
        );
        // At the ends, and past them.
        assert_eq!(
            after(QueuePress::Next(5), view(4, QueueForm::Full), 5),
            view(4, QueueForm::Full)
        );
        assert_eq!(
            after(QueuePress::Prev(0), view(0, QueueForm::Full), 5),
            view(0, QueueForm::Full)
        );
        assert_eq!(
            after(QueuePress::Collapse(99), at, 3),
            view(2, QueueForm::Collapsed)
        );
        assert_eq!(
            after(QueuePress::Next(99), view(9, QueueForm::Full), 3),
            view(2, QueueForm::Full)
        );
    }

    #[test]
    fn after_with_one_page_stays_on_it() {
        let at = view(0, QueueForm::Full);
        for press in ALL {
            assert_eq!(after(press, at, 1).page, 0, "{press:?}");
        }
        assert_eq!(after(QueuePress::Last, at, 1), at);
    }

    // ---- render ----

    #[tokio::test]
    async fn render_clamps_the_page_and_carries_the_ids() {
        let data = data_with_queue(25).await;
        let entries = data.queue(GUILD).entries();
        let last = calculate_num_pages(&entries) - 1;
        let (out, kept) = render(&data, GUILD, &entries, view(99, QueueForm::Full)).await;
        assert_eq!(kept, view(last, QueueForm::Full));
        assert_eq!(
            button_ids(&out),
            [
                "q:first".to_owned(),
                format!("q:prev:{}", last - 1),
                format!("q:next:{}", last + 1),
                "q:last".to_owned(),
                format!("q:collapse:{last}"),
            ]
        );
        let (out, kept) = render(&data, GUILD, &entries, view(1, QueueForm::Collapsed)).await;
        assert_eq!(kept, view(1, QueueForm::Collapsed));
        assert_eq!(button_ids(&out), ["q:expand:1"]);
        let footer = out.cards[0].footer.as_ref().unwrap().text.clone();
        assert!(footer.contains("Track 1 of 25"), "{footer}");
    }

    // ---- adopt ----

    #[tokio::test]
    async fn adopt_deletes_the_replaced_message_and_tracks_the_new_one() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), view(1, QueueForm::Full)).await;
        let fake = FakeTransport::default();
        adopt(
            &data,
            &fake,
            GUILD,
            tracked(200),
            view(0, QueueForm::Collapsed),
        )
        .await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
        assert_eq!(
            slot_of(&data).await,
            (Some(tracked(200)), view(0, QueueForm::Collapsed))
        );
    }

    #[tokio::test]
    async fn adopt_still_tracks_when_the_delete_fails() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let fake = FakeTransport::default();
        *fake.delete_error.lock().unwrap() =
            Some(TransportError::Other("Missing Permissions".into()));
        adopt(&data, &fake, GUILD, tracked(200), View::default()).await;
        assert_eq!(fake.ops(), vec![Op::Delete(5, 100)]);
        assert_eq!(slot_of(&data).await.0, Some(tracked(200)));
    }

    #[tokio::test]
    async fn adopt_into_an_empty_slot_deletes_nothing() {
        let data = data_with_queue(3).await;
        let fake = FakeTransport::default();
        adopt(&data, &fake, GUILD, tracked(200), View::default()).await;
        assert!(fake.ops().is_empty());
        assert_eq!(slot_of(&data).await.0, Some(tracked(200)));
    }

    // ---- redraw ----

    fn fake() -> Arc<FakeTransport> {
        Arc::new(FakeTransport::default())
    }

    async fn idle(data: &Data) {
        settle(wait_idle(data, GUILD)).await;
    }

    /// Ask for a redraw and wait until it is drawn.
    async fn draw<T: Transport + 'static>(data: &Data, transport: &Arc<T>) {
        redraw(data, transport.clone(), GUILD).await;
        idle(data).await;
    }

    #[tokio::test]
    async fn redraw_edits_in_place_with_the_slots_view() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), view(1, QueueForm::Full)).await;
        let fake = fake();
        draw(&data, &fake).await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
        let sent = fake.sent.lock().unwrap();
        assert_eq!(
            button_ids(&sent[0]),
            ["q:first", "q:prev:0", "q:next:2", "q:last", "q:collapse:1"]
        );
    }

    #[tokio::test]
    async fn redraw_with_no_message_does_nothing() {
        let data = data_with_queue(3).await;
        let fake = fake();
        draw(&data, &fake).await;
        assert!(fake.ops().is_empty());
    }

    #[tokio::test]
    async fn redraw_forgets_a_message_that_is_gone() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let fake = fake();
        *fake.edit_error.lock().unwrap() = Some(TransportError::UnknownMessage);
        draw(&data, &fake).await;
        assert_eq!(slot_of(&data).await.0, None);
        // Nothing is reposted, and a later redraw has nothing to edit.
        *fake.edit_error.lock().unwrap() = None;
        draw(&data, &fake).await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
    }

    #[tokio::test]
    async fn redraw_keeps_a_message_whose_edit_failed_and_is_not_stuck() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let fake = fake();
        *fake.edit_error.lock().unwrap() =
            Some(TransportError::Other("Missing Permissions".into()));
        draw(&data, &fake).await;
        assert_eq!(slot_of(&data).await.0, Some(tracked(100)));
        *fake.edit_error.lock().unwrap() = None;
        draw(&data, &fake).await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100), Op::Edit(5, 100)]);
    }

    #[tokio::test]
    async fn redraw_stores_the_clamped_page() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), view(99, QueueForm::Full)).await;
        let fake = fake();
        draw(&data, &fake).await;
        let entries = data.queue(GUILD).entries();
        let last = calculate_num_pages(&entries) - 1;
        assert_eq!(slot_of(&data).await.1, view(last, QueueForm::Full));
    }

    /// A transport whose first edit waits to be released.
    #[derive(Default)]
    struct Held {
        inner: FakeTransport,
        /// Edits held beyond the first.
        extra_holds: AtomicUsize,
        edits: AtomicUsize,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[serenity::async_trait]
    impl Transport for Held {
        async fn send(
            &self,
            channel: GenericChannelId,
            out: Rendered,
        ) -> Result<MessageId, TransportError> {
            self.inner.send(channel, out).await
        }
        async fn edit(
            &self,
            channel: GenericChannelId,
            id: MessageId,
            out: Rendered,
        ) -> Result<(), TransportError> {
            let n = self.edits.fetch_add(1, Ordering::SeqCst);
            if n <= self.extra_holds.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.edit(channel, id, out).await
        }
        async fn delete(
            &self,
            channel: GenericChannelId,
            id: MessageId,
        ) -> Result<(), TransportError> {
            self.inner.delete(channel, id).await
        }
        async fn clear_components(
            &self,
            channel: GenericChannelId,
            id: MessageId,
        ) -> Result<(), TransportError> {
            self.inner.clear_components(channel, id).await
        }
        fn last_message_id(&self, g: GuildId, c: GenericChannelId) -> Option<MessageId> {
            self.inner.last_message_id(g, c)
        }
    }

    async fn settle<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), f)
            .await
            .expect("timed out")
    }

    #[tokio::test]
    async fn redraws_asked_for_during_one_fold_into_one_more() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let held = Arc::new(Held::default());
        redraw(&data, held.clone(), GUILD).await;
        settle(held.entered.notified()).await;

        // The queue grows while the first edit is out.
        queue_on(&data.music_data(), 4).await;
        for _ in 0..3 {
            settle(redraw(&data, held.clone(), GUILD)).await;
        }
        assert_eq!(held.edits.load(Ordering::SeqCst), 1);

        held.release.notify_one();
        idle(&data).await;
        assert_eq!(held.edits.load(Ordering::SeqCst), 2);
        assert_eq!(held.inner.ops(), vec![Op::Edit(5, 100), Op::Edit(5, 100)]);
        // The trailing pass drew the queue as it was then, not as it was when asked.
        let now = data.queue(GUILD).entries();
        let drawn = |i: usize| format!("{:?}", held.inner.sent.lock().unwrap()[i].cards);
        let expected = format!("{:?}", [create_queue_embed(&now, 0).await]);
        assert_eq!(drawn(1), expected);
        assert_ne!(drawn(0), drawn(1));

        // And it is idle again.
        draw(&data, &held).await;
        assert_eq!(held.edits.load(Ordering::SeqCst), 3);
    }

    /// The caller of a redraw never waits on Discord, however long the passes
    /// take and however long requests keep arriving: three passes are held in
    /// turn, and every call, the one that claims and the ones that fold, comes
    /// straight back.
    #[tokio::test]
    async fn a_caller_is_not_held_while_passes_run_and_requests_keep_folding() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let held = Arc::new(Held::default());
        held.extra_holds.store(2, Ordering::SeqCst);
        settle(redraw(&data, held.clone(), GUILD)).await;
        for pass in 1..=3 {
            settle(held.entered.notified()).await;
            assert_eq!(held.edits.load(Ordering::SeqCst), pass);
            if pass < 3 {
                // Someone asks again during every held pass.
                settle(redraw(&data, held.clone(), GUILD)).await;
            }
            held.release.notify_one();
        }
        idle(&data).await;
        // One pass for the claim, one more for each request that arrived.
        assert_eq!(held.edits.load(Ordering::SeqCst), 3);
        assert_eq!(data.queue_panel(GUILD).lock().await.in_flight, None);
    }

    #[tokio::test]
    async fn a_task_that_is_dropped_mid_edit_frees_the_slot_for_a_newer_redraw() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let held = Arc::new(Held::default());
        held.extra_holds.store(1, Ordering::SeqCst);
        redraw(&data, held.clone(), GUILD).await;
        settle(held.entered.notified()).await;
        let first = data.queue_panel(GUILD).lock().await.task.take().unwrap();
        first.abort();
        let _ = first.await;
        assert_eq!(data.queue_panel(GUILD).lock().await.in_flight, None);

        // A newer redraw gets its edit out, and later requests fold into it.
        redraw(&data, held.clone(), GUILD).await;
        settle(held.entered.notified()).await;
        assert_eq!(held.edits.load(Ordering::SeqCst), 2);
        for _ in 0..3 {
            settle(redraw(&data, held.clone(), GUILD)).await;
        }
        assert_eq!(held.edits.load(Ordering::SeqCst), 2);
        held.release.notify_one();
        idle(&data).await;
        assert_eq!(held.edits.load(Ordering::SeqCst), 3);
        assert_eq!(data.queue_panel(GUILD).lock().await.in_flight, None);
    }

    /// A transport whose edit panics.
    struct Panicky;

    #[serenity::async_trait]
    impl Transport for Panicky {
        async fn send(
            &self,
            _: GenericChannelId,
            _: Rendered,
        ) -> Result<MessageId, TransportError> {
            unreachable!()
        }
        async fn edit(
            &self,
            _: GenericChannelId,
            _: MessageId,
            _: Rendered,
        ) -> Result<(), TransportError> {
            panic!("the transport blew up")
        }
        async fn delete(&self, _: GenericChannelId, _: MessageId) -> Result<(), TransportError> {
            unreachable!()
        }
        async fn clear_components(
            &self,
            _: GenericChannelId,
            _: MessageId,
        ) -> Result<(), TransportError> {
            unreachable!()
        }
        fn last_message_id(&self, _: GuildId, _: GenericChannelId) -> Option<MessageId> {
            None
        }
    }

    #[tokio::test]
    async fn a_task_that_panics_releases_its_claim() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        redraw(&data, Arc::new(Panicky), GUILD).await;
        let task = data.queue_panel(GUILD).lock().await.task.take().unwrap();
        assert!(settle(task).await.unwrap_err().is_panic());
        // The release may be on a short task if the lock was busy; wait for it.
        settle(async {
            while data.queue_panel(GUILD).lock().await.in_flight.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let fake = fake();
        draw(&data, &fake).await;
        assert_eq!(fake.ops(), vec![Op::Edit(5, 100)]);
    }

    #[tokio::test]
    async fn a_stale_guard_leaves_a_newer_redraws_claim_alone() {
        let data = data_with_queue(3).await;
        let slot = data.queue_panel(GUILD);
        slot.lock().await.in_flight = Some(2);
        // An armed guard of generation 1 (a redraw that long since ended).
        drop(InFlight {
            slot: slot.clone(),
            generation: 1,
            armed: true,
        });
        assert_eq!(slot.lock().await.in_flight, Some(2));
        // Its own claim it does release, and a disarmed guard releases nothing.
        drop(InFlight {
            slot: slot.clone(),
            generation: 2,
            armed: false,
        });
        assert_eq!(slot.lock().await.in_flight, Some(2));
        drop(InFlight {
            slot: slot.clone(),
            generation: 2,
            armed: true,
        });
        assert_eq!(slot.lock().await.in_flight, None);
    }

    #[tokio::test]
    async fn on_the_spawned_path_a_guard_releases_its_own_claim_and_only_that() {
        let data = data_with_queue(3).await;
        let slot = data.queue_panel(GUILD);
        slot.lock().await.in_flight = Some(2);
        // With the lock held the drops cannot `try_lock` and must spawn. The
        // stale guard's task queues for the lock first (the mutex is fair), so
        // once the later gen-2 one has released, the stale one has run too.
        let busy = slot.lock().await;
        let guard = |generation| InFlight {
            slot: slot.clone(),
            generation,
            armed: true,
        };
        drop(guard(1));
        drop(guard(2));
        drop(busy);
        settle(async {
            while slot.lock().await.in_flight.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(slot.lock().await.in_flight, None);
    }

    #[tokio::test]
    async fn a_normal_exit_leaves_the_slot_idle_and_ready() {
        let data = data_with_queue(3).await;
        track(&data, tracked(100), View::default()).await;
        let fake = fake();
        draw(&data, &fake).await;
        assert_eq!(data.queue_panel(GUILD).lock().await.in_flight, None);
        draw(&data, &fake).await;
        assert_eq!(fake.ops().len(), 2);
    }

    #[tokio::test]
    async fn a_one_page_message_has_distinct_ids() {
        let data = data_with_queue(2).await;
        let entries = data.queue(GUILD).entries();
        let (out, _) = render(&data, GUILD, &entries, View::default()).await;
        assert_eq!(
            button_ids(&out),
            ["q:first", "q:prev:0", "q:next:1", "q:last", "q:collapse:0"]
        );
    }

    // ---- press ----

    #[tokio::test]
    async fn press_on_the_queue_message_updates_the_view_and_renders_it() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), view(0, QueueForm::Full)).await;
        let out = press(&data, GUILD, tracked(100), "q:next:1").await.unwrap();
        assert_eq!(
            button_ids(&out),
            ["q:first", "q:prev:0", "q:next:2", "q:last", "q:collapse:1"]
        );
        assert_eq!(
            slot_of(&data).await,
            (Some(tracked(100)), view(1, QueueForm::Full))
        );
        let out = press(&data, GUILD, tracked(100), "q:collapse:1")
            .await
            .unwrap();
        assert_eq!(button_ids(&out), ["q:expand:1"]);
        assert_eq!(slot_of(&data).await.1, view(1, QueueForm::Collapsed));
    }

    #[tokio::test]
    async fn press_with_no_queue_message_adopts_the_pressed_one() {
        let data = data_with_queue(25).await;
        let out = press(&data, GUILD, tracked(100), "q:last").await.unwrap();
        assert!(!button_ids(&out).is_empty());
        let (message, v) = slot_of(&data).await;
        assert_eq!(message, Some(tracked(100)));
        assert_eq!(v.form, QueueForm::Full);
        assert!(v.page > 0);
    }

    #[tokio::test]
    async fn press_on_another_message_updates_it_once_without_adopting() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), view(0, QueueForm::Full)).await;
        let out = press(&data, GUILD, tracked(999), "q:next:1").await.unwrap();
        assert_eq!(button_ids(&out)[2], "q:next:2");
        assert_eq!(
            slot_of(&data).await,
            (Some(tracked(100)), view(0, QueueForm::Full))
        );
    }

    #[tokio::test]
    async fn press_with_a_foreign_id_is_none_and_changes_nothing() {
        let data = data_with_queue(3).await;
        assert!(press(&data, GUILD, tracked(100), "np:skip").await.is_none());
        assert!(press(&data, GUILD, tracked(100), "q:nope").await.is_none());
        assert_eq!(slot_of(&data).await.0, None);
    }

    #[tokio::test]
    async fn a_press_during_a_redraw_is_drawn_by_its_trailing_pass() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), view(0, QueueForm::Full)).await;
        let held = Arc::new(Held::default());
        redraw(&data, held.clone(), GUILD).await;
        settle(held.entered.notified()).await;
        settle(press(&data, GUILD, tracked(100), "q:next:1"))
            .await
            .unwrap();
        held.release.notify_one();
        idle(&data).await;
        assert_eq!(held.edits.load(Ordering::SeqCst), 2);
        let sent = held.inner.sent.lock().unwrap();
        assert_eq!(button_ids(&sent[0])[2], "q:next:1");
        assert_eq!(button_ids(&sent[1])[2], "q:next:2");
    }

    #[tokio::test]
    async fn a_press_in_a_guild_with_no_queue_makes_none() {
        let data = Data(Arc::new(crate::DataInner::default()));
        for id in ["q:next:1", "q:collapse:0"] {
            let out = press(&data, GUILD, tracked(100), id).await;
            assert!(out.is_some(), "{id}");
        }
        assert!(data.queues.existing(GUILD).is_none());
    }

    // ---- answer ----

    #[tokio::test]
    async fn a_press_is_answered_with_an_update_of_the_message() {
        let data = data_with_queue(25).await;
        track(&data, tracked(100), View::default()).await;
        let via = FakePress::default();
        answer(&data, &via, GUILD, tracked(100), "q:next:1").await;
        match via.ops().as_slice() {
            [PressOp::Update { rows, .. }] => assert_eq!(*rows, 1),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unusable_id_is_acknowledged() {
        let data = data_with_queue(3).await;
        let via = FakePress::default();
        answer(&data, &via, GUILD, tracked(100), "q:").await;
        assert_eq!(via.ops(), vec![PressOp::Acknowledge]);
    }
}
