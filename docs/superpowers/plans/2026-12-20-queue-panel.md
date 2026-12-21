# Queue Panel Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One queue message per server, edited in place, with buttons that carry their intent and work until the message is gone, built on a panel piece shared with the now-playing status.

**Architecture:** Task 1 extracts the tracked-message mechanics from `messaging/status.rs` into `messaging/panel.rs` with no behaviour change. Task 2 builds `messaging/queue_panel.rs` (slot, ids, render, show, redraw with coalescing, press) and routes `q:` presses to it. Task 3 switches `/queue` and every redraw caller to it and deletes the old bookkeeping.

**Tech Stack:** Rust workspace (poise/serenity/songbird); the `Transport` trait in `crack-common/src/transport.rs` and its test fakes.

**Spec:** `docs/superpowers/specs/2026-12-20-queue-panel-design.md`

## Global Constraints

- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`.
- Before every commit: `cargo +nightly fmt --all`; `cargo clippy --workspace --all-targets -- -D warnings` clean; tests of the crates touched pass.
- Typed serde only: no `serde_json::json!` / `serde_json::Value` for data we own.
- No lock (a slot mutex, the guild cache mutex, the queue lease) is held across a Discord HTTP call. 🪤 A dashmap reference is never held across an `.await` (see `Data::status_slot`).
- The now-playing status behaves exactly as before; its existing tests keep their assertions.
- The full and collapsed views' content is unchanged. Button labels are unchanged.
- Button ids exactly: `q:first`, `q:prev:<page>`, `q:next:<page>`, `q:last`, `q:collapse:<page>`, `q:expand:<page>`, `<page>` zero-based decimal. Prefix constant `Q_PREFIX = "q:"`. No two buttons in one message share an id.
- The queue message never moves except by `/queue`; a redraw only edits.
- TDD: tests first, seen failing.
- Every commit message ends with exactly these two lines and no other `Co-Authored-By`:
  ```
  Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s
  Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)
  ```
- Do not push, open PRs, or touch anything outside this working tree.

## Review Focus

- A press id that is malformed, has a page far past the end, or names a form the message is already in: answered without panic, page clamped.
- A redraw arriving while a press is being answered, and a press arriving during a redraw: the message ends in the state the press chose.
- The tracked message deleted by hand: the next redraw forgets it quietly and later redraws do nothing; `/queue` still works.
- Redraw requests while one is in flight: exactly one more runs afterwards, with the latest queue; none lost, none piled up; a failed edit does not leave the "in flight" flag stuck.
- `/queue` when the bot is not in voice, and during a Guilty Pleasure game (whatever `/queue` does today in those cases must stay).

---

### Task 1: The shared panel piece

**Files:**
- Create: `crack-core/src/messaging/panel.rs` (declare in `messaging/mod.rs`)
- Modify: `crack-core/src/messaging/status.rs`

**Interfaces — Produces:**

```rust
// crack-core::messaging::panel
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tracked { pub channel: GenericChannelId, pub id: MessageId }
pub enum Placement { Edit, Replace, Send }           // moved from status.rs, re-exported there
pub fn placement(current: Option<&Tracked>, target: GenericChannelId, channel_last: Option<MessageId>) -> Placement;
pub fn newest_known(cached: Option<MessageId>, after: Option<(GenericChannelId, MessageId)>, target: GenericChannelId) -> Option<MessageId>; // moved
/// What an in-place edit found.
pub enum Edited { Done, Gone, Failed }                // Gone = TransportError::UnknownMessage
pub async fn edit(transport: &dyn Transport, at: Tracked, out: Rendered, what: &str) -> Edited;   // logs Failed as status.rs does today, naming `what`
pub async fn remove(transport: &dyn Transport, at: Tracked, what: &str);                             // delete; UnknownMessage ignored, other errors logged
pub async fn send(transport: &dyn Transport, target: GenericChannelId, out: Rendered, what: &str) -> Option<Tracked>;
/// Edit in place while still the newest in `target`, else delete and send at the bottom. The status's float.
pub async fn float(transport: &dyn Transport, current: Option<Tracked>, guild: GuildId, target: GenericChannelId, out: Rendered, after: Option<(GenericChannelId, MessageId)>, what: &str) -> Option<Tracked>;
```

`status.rs` keeps `Phase`, `StatusMessage`, `StatusSlot` and all its public functions with the same signatures; `apply_after` becomes a thin use of `panel::float`. Behaviour and log wording stay as they are (the word "status" comes in through `what`).

- [ ] **Step 1: Tests first** in `panel.rs` for `edit` (Done / Gone / Failed), `remove` (ok, unknown message, other error), `send` (ok, error → None), `float` (each `Placement`, an edit that finds the message gone falls through to a send, a failed edit returns None without sending — as `apply_after` does today). Move the `placement` / `newest_known` tests with the functions.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement; point `status.rs` at it.**
- [ ] **Step 4: `cargo test -p crack-core --lib` passes with every pre-existing status test still present and unmodified in what it asserts; fmt; clippy.**
- [ ] **Step 5: Commit** `refactor(messaging): the tracked-message mechanics behind the status move to a shared panel`.

### Task 2: The queue panel

**Files:**
- Create: `crack-core/src/messaging/queue_panel.rs` (declare in `messaging/mod.rs`)
- Modify: `crack-core/src/lib.rs` (`queue_panels` map on `DataInner`, beside `status_slots`), `crack-core/src/messaging/interface.rs` (`create_queue_btns` ids), `crack-core/src/handlers/serenity.rs` (route `q:` presses), `crack-core/src/economy/buttons.rs` only if its list of foreign prefixes (near line 499) must learn `q:`

**Interfaces — Consumes:** `panel::{Tracked, edit, remove, Edited}` (Task 1); `QueueForm`; `create_queue_embed`, `create_collapsed_queue_embed`; the render logic now in `commands/music/queue.rs::render_queue_message` (move it here; leave the old function calling the new one until Task 3 deletes it).

**Interfaces — Produces:**

```rust
pub const Q_PREFIX: &str = "q:";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePress { First, Prev(usize), Next(usize), Last, Collapse(usize), Expand(usize) }
impl QueuePress { pub fn id(self) -> String; pub fn parse(id: &str) -> Option<Self>; }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct View { pub page: usize, pub form: QueueForm }
/// Where `press` leads from `view`, clamped to `num_pages` (≥ 1).
pub fn after(press: QueuePress, view: View, num_pages: usize) -> View;
#[derive(Debug, Default)]
pub struct QueueSlot { pub message: Option<Tracked>, pub view: View, /* + coalescing state */ }
impl Data { pub fn queue_panel(&self, guild: GuildId) -> Arc<tokio::sync::Mutex<QueueSlot>>; } // clone out of the dashmap, as status_slot does
/// The queue message for `view`, and `view` with its page clamped.
pub async fn render(data: &Data, guild: GuildId, entries: &[QueueEntry], view: View) -> (Rendered, View);
/// Make `message` (already posted, showing `view`) the server's queue message; delete the one it replaces.
pub async fn adopt(data: &Data, transport: &dyn Transport, guild: GuildId, message: Tracked, view: View);
/// Bring the server's queue message up to date in place. No message tracked: nothing. Coalesced as the spec says.
pub async fn redraw(data: &Data, transport: &dyn Transport, guild: GuildId);
/// Answer a `q:` press on `pressed`: returns what to show there, having updated or adopted the slot as the spec says.
pub async fn press(data: &Data, guild: GuildId, pressed: Tracked, id: &str) -> Option<Rendered>; // None: not a queue id
/// The gateway entry: parse, call `press`, answer the interaction with an UpdateMessage.
pub async fn handle(data: &Data, ctx: &serenity::all::Context, i: &ComponentInteraction);
```

`create_queue_btns(form, page, num_pages)` now gives the ids above: Full → `q:first`, `q:prev:<page-1>`, `q:next:<page+1>`, `q:last`, `q:collapse:<page>` (prev/next targets saturate and are clamped at press time; disabled states as today); Collapsed → `q:expand:<page>`.

`redraw` reads the entries itself (`data.queue(guild).entries()`), so every caller asks the same question. A `Gone` edit clears `message`; a `Failed` edit leaves it and logs. The in-flight flag is cleared on every exit path.

- [ ] **Step 1: Tests first:** `QueuePress` id/parse round trip for every variant, rejection of malformed ids (`q:`, `q:prev:`, `q:prev:x`, `q:next:99999999999999999999`, `np:skip`), distinct ids within each rendered row at page 0, a middle page and the last page; `after` for every press at first/middle/last page and with `num_pages == 1`, and with a page past the end (clamped); `render` clamps and carries the right ids; `adopt` deletes the replaced message, tracks the new one, and still tracks it when the delete fails; `redraw` edits in place with the slot's view, does nothing with no message, forgets a `Gone` message, keeps a `Failed` one; coalescing — with one edit held in flight (a fake transport that blocks on a `Notify`), three more `redraw` calls return at once and exactly one further edit happens afterwards, rendering the latest entries; a failed edit does not leave later redraws stuck; `press` — updates the view and returns the new render for the tracked message, adopts when the slot is empty, does not adopt when the slot tracks another message, `None` for a non-queue id; a press during an in-flight redraw ends with the pressed view on the next redraw.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement; add the `q:` route in `handlers/serenity.rs` beside the `np:` one.**
- [ ] **Step 4: `cargo test -p crack-core --lib` passes; fmt; clippy.** (The old `/queue` loop still compiles and still matches the old ids nowhere: say in the report what a press on a `/queue` message does at this commit.)
- [ ] **Step 5: Commit** `feat(queue): a per-server queue panel with buttons that carry their intent`.

### Task 3: `/queue` and the redraws use the panel; the old bookkeeping goes

**Files:**
- Modify: `crack-core/src/commands/music/queue.rs`, `crack-core/src/handlers/track_end.rs` (`update_queue_messages`, `ModifyQueueHandler`), `crack-core/src/music/core_surface.rs`, `crack-core/src/music/queue_logged.rs` (`redraw_queue` and the other `update_queue_messages` callers), `crack-core/src/commands/music/doplay.rs`, `crack-core/src/utils.rs` (`forget_queue_message`), `crack-guild/src/cache.rs` (`queue_messages`, `QueueMessage`, `QueueMessageState`), messages/cards for "queue expired" if nothing else uses them, `CHANGELOG.md`, `Cargo.toml` (workspace version `0.58.0`), `Cargo.lock`

Behaviour:
- `/queue` keeps its current preconditions and errors, renders with `View { page: 0, form: effective_queue_form(..) }`, sends that as its reply, and calls `adopt` with the reply's channel and id. It returns at once: no collector loop, no timeout, no "expired" edit.
- Every former caller of `update_queue_messages` calls `queue_panel::redraw` (keep a thin `update_queue_messages` only if removing it would touch more than a handful of call sites; its `tracks` argument is then unused and should go).
- `ModifyQueueHandler` and the `add_listener` call in `/queue` go, IF track ends already reach a redraw through `CoreSurface::settle(Settle::QueueMessages)`; verify by reading where `Settle::QueueMessages` is raised, and say what you found. If some queue change only reached the queue message through that listener, give it a redraw another way and name it in the report.
- Delete what is now unused: `GuildCache.queue_messages` and its types and tests, `forget_queue_message`, `pressed`, `keep_clamped_page`, `render_queue_message`, the expired card. Leave the two generic paging helpers in `utils.rs` alone if other commands use them.
- CHANGELOG: rename nothing above; add under `## Unreleased`, then rename that heading to `## v0.58.0 (2026-12-20)` and leave a new empty `## Unreleased` above it (do not disturb the header paragraph). `### Changed`: one queue message per server — `/queue` again moves it to the bottom of the chat and removes the old one; it no longer expires after an hour; its buttons keep working after a restart; it is redrawn at most once at a time, so it keeps up while several playlists load. `### Notes`: queue messages posted before this release have buttons that no longer respond; run `/queue` once. Run `python3 scripts/check_changelog.py` and `python3 scripts/check_waivers.py`.

- [ ] **Step 1: Tests first:** the function `/queue` uses to pick its first view follows the setting; a `/queue` reply is adopted and the previous queue message deleted (through the fake transport); whatever test pinned the old per-message behaviour is replaced by its panel equivalent, not just deleted — list each removed test and what replaces it in the report.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Full gate:** fmt; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; both python checks.
- [ ] **Step 5: Commit** `feat(queue): /queue shows the server's one queue message (v0.58.0)`.
