# Collapsed Queue View Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A compact form of the queue message (turn order, next song, queue position, total and remaining time), a button that flips one message between the two forms, and a per-server setting for the starting form.

**Architecture:** A pure summary function turns the queue's entries, blocks and playback position into a `QueueSummary`; a second card builder renders it. Each live queue message keeps its form beside its page. The setting copies the `play_mode` pattern end to end (nullable column, env default, admin command).

**Tech Stack:** Rust workspace (poise/serenity, sqlx offline mode), existing `Card`/`Row` rendering types.

**Spec:** `docs/superpowers/specs/2026-12-20-collapsed-queue-view-design.md`

## Global Constraints

- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`.
- Before every commit: `cargo +nightly fmt --all`; `cargo clippy --workspace --all-targets -- -D warnings` clean; the tests of the crates touched pass.
- Typed serde only: no `serde_json::json!` / `serde_json::Value` for data we own.
- No change to the full view's content or paging, or to the now-playing message.
- The button never changes the server's setting; the setting never changes a message already posted.
- Stored values are exactly `full` and `collapsed`; NULL means not chosen. Env var is exactly `QUEUE_VIEW`; unset or unreadable means `full` (unreadable also warns).
- Button ids are exactly `collapse` and `expand`; labels `Collapse` and `Expand`. Paging ids `<<`, `<`, `>`, `>>` are unchanged.
- Turn order shows at most 10 people, then a line `and N more`.
- A time figure is prefixed `at least ` while any counted track is still loading (`pending`).
- Every commit message ends with exactly these two lines and no other `Co-Authored-By`:
  ```
  Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s
  Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)
  ```
- Do not push, open PRs, or touch any repo or host other than this working tree.

## Review Focus

- A queue with nothing playing, or one track and nothing upcoming: no turn order, no divide-by-zero, no panic.
- A person with two blocks: one turn-order line, counts summed across both.
- A redraw (track end, playlist loading) arriving between a button press and its response: the message keeps the form the button chose.
- An embed field over Discord's 1024-character limit: long titles in ten turn-order lines must be cut, never rejected.
- A database that has not had the migration applied to a row's guild (NULL) and a stored value that is not a form: both fall back to the bot default.

---

### Task 1: The summary and its card

**Files:**
- Create: `crack-types/src/queue_form.rs` (export from `crack-types/src/lib.rs`)
- Create: `crack-core/src/messaging/queue_summary.rs` (declare in `crack-core/src/messaging/mod.rs`)
- Modify: `crack-core/src/messaging/interface.rs` (buttons only)

**Interfaces — Produces:**

```rust
// crack-types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueForm { #[default] Full, Collapsed }
// Display / FromStr: "full" / "collapsed" (FromStr error is a String naming the bad value)
pub const QUEUE_VIEW_ENV: &str = "QUEUE_VIEW";
pub fn default_queue_form_from(env: impl Fn(&str) -> Option<String>) -> QueueForm; // trims, lowercases; bad value warns, gives Full

// crack-core::messaging::queue_summary
pub struct Turn { pub owner: Requester, pub place: usize, pub of: usize, pub next_title: Option<String> } // None: still loading
pub struct QueueSummary {
    pub turns: Vec<Turn>,          // every person with upcoming tracks, in order of their next track
    pub place: usize, pub of: usize, // current track in the whole queue
    pub total: Duration, pub remaining: Duration,
    pub at_least: bool,
}
pub fn summarize(entries: &[QueueEntry], blocks: &[BlockView], position: Duration) -> Option<QueueSummary>; // None: nothing playing
pub fn create_collapsed_queue_embed(entries: &[QueueEntry], blocks: &[BlockView], position: Duration) -> Card;

// crack-core::messaging::interface
pub fn create_queue_btns(form: QueueForm, page: usize, num_pages: usize) -> Vec<Row>;
// Full: the four existing nav buttons + `collapse`; Collapsed: only `expand`.
```

Definitions (from the spec):
- `entries` is in play order, `[0]` current. A turn's owner is the entry's `requester`; entries with `requester == None` are counted in the totals but get no turn line.
- Per person: `played` = sum of `blocks[..].played.len()` over that owner's blocks that still have `remaining` ids or hold the current entry; `left` = that owner's entries in `entries[1..]`; plus 1 if they own the current entry (it counts as played-through for place). `place = played + (owns current as usize) + 1`, `of = played + (owns current as usize) + left`.
- Whole queue: `played_all` = sum of `played.len()` over blocks with `remaining` non-empty or holding the current entry; `place = played_all + 1`; `of = played_all + entries.len()`.
- `total` = durations of those played tracks + all of `entries`; `remaining` = (current duration − `position`, saturating) + durations of `entries[1..]`. `at_least` if any counted entry is `pending` or has no duration.

Card layout: fields "Now playing" (same text as the full view's first field, plus ` • <position> / <duration>` when the duration is known), "Up next" (`entries[1]` as the full view's line renders one track; omitted when there is none), "Turn order" (numbered lines `N. <mention or Autoplay>  PP/TT  <title or loading…>`; omitted when there are no turns), and a footer `Track P of T • <total> total • <remaining> remaining`. Reuse `track_text`, `TrackLabel`, the existing duration helper and the existing string constants in `interface.rs`; add new constants beside them. Cut each turn line's title so the field stays within the existing `FIELD_MAX`.

- [ ] **Step 1: Tests first** — in `queue_form.rs`: round-trip of both values; `default_queue_form_from` for unset, `" Collapsed "`, `"nope"`, `""`. In `queue_summary.rs`, with hand-built `QueueEntry`/`BlockView` values:
  - `nothing_playing_is_none`
  - `one_track_and_nothing_upcoming` → `turns` empty, `place 1 of 1`, `remaining = duration − position`
  - `round_robin_order_gives_turns_in_order_of_next_track` (entries a1,b1,c1,a2,c2 → turns b, c, a)
  - `a_person_with_two_blocks_gets_one_line_with_summed_counts`
  - `counts_after_tracks_have_played` (a block with 6 played, current is its 7th, 3 left → that owner's next is `08/10`; whole-queue place counts the 6)
  - `a_loading_track_makes_the_times_at_least_and_its_title_none`
  - `position_past_the_duration_saturates`
  - card: `more_than_ten_people_ends_with_and_n_more`; `long_titles_stay_within_the_field_limit`; `autoplay_is_named_autoplay`; empty queue renders the existing "nothing is playing" text with no turn-order field and no footer.
  - buttons: Full has five with the fifth id `collapse`; Collapsed has exactly one, id `expand`; paging buttons' disabled states unchanged from `create_nav_btns`.
- [ ] **Step 2: Run them, see them fail to compile / fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test -p crack-types -p crack-core --lib queue_` passes; fmt; clippy.**
- [ ] **Step 5: Commit** `feat(queue): the collapsed queue summary and its card`.

### Task 2: The setting and `/queueview`

**Files:** follow every file `play_mode` touches (find them with `grep -rln play_mode --include=*.rs --include=*.sql .` and `git show 76e4b351 --stat` / the commit that added `migrations/20261219120000_play_mode.sql`):
- Create: `migrations/20261220120000_queue_view.sql` and its copy under `crack-core/test_migrations/`
- Modify: `crack-guild/src/settings.rs`, `crack-guild/src/operations.rs`, `crack-core/src/guild/data_impl.rs`, the `.sqlx/` offline query files, `crack-core/src/config.rs`, `crack-core/src/lib.rs`, `crack-common/src/message.rs`, `crack-common/src/messages.rs`
- Create: `crack-core/src/commands/music/queueview.rs`; register it wherever `playmode` is registered (command list, help, any command-count or docs test that lists commands)
- Modify: docs that list settings/env vars where `QUEUE_PLAY_MODE` appears

**Interfaces — Consumes:** `QueueForm`, `default_queue_form_from` (Task 1).

**Interfaces — Produces:**

```rust
// GuildSettingsOperations
fn get_queue_view(&self, guild_id: GuildId) -> impl Future<Output = Option<String>>;
fn set_queue_view(&self, guild_id: GuildId, form: Option<String>) -> impl Future<Output = Result<(), _>>; // same error type as set_play_mode
// DataInner
pub queue_form_default: QueueForm, // from QUEUE_VIEW at startup, beside play_mode_default
// crack-core::music (beside effective_play_mode) or crack-core::guild — builder's choice, re-exported as:
pub async fn effective_queue_form(data: &Data, guild: GuildId) -> QueueForm;
// CrackedMessage
QueueViewIs { form: String, is_default: bool }, QueueViewSet { form: String, is_default: bool }
```

Migration text: `ALTER TABLE guild_settings ADD COLUMN IF NOT EXISTS queue_view TEXT NULL;` with a comment like the play-mode one. `/queueview [full|collapsed|default]`: same attributes, permissions (`ADMINISTRATOR`), help flag and reply style as `/playmode`; no argument reports, an argument stores (`default` stores NULL). Message wording mirrors the play-mode messages, saying "queue view".

The `.sqlx` files: this repo builds with sqlx offline data. See how the play-mode commit regenerated them (look for a script or doc: `grep -rn "sqlx prepare" --include=*.md --include=*.sh --include=*.toml --include=*.yml .`). If you cannot regenerate them (no database reachable), stop and report NEEDS_CONTEXT with what you found; do not hand-edit hashes blindly.

- [ ] **Step 1: Tests first**, mirroring the play-mode tests one for one: operations get/set/clear (`crack-guild/src/operations.rs`), `effective_queue_form` (unset → default; set → stored; garbage stored → default with a warning; default configured `Collapsed` → `Collapsed`), command `report`/`change` (reports default vs chosen; `default` clears), message rendering for the two new messages.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test -p crack-guild -p crack-common -p crack-core` passes, including any command-list/docs tests; fmt; clippy.**
- [ ] **Step 5: Commit** `feat(settings): a per-server queue view setting and /queueview`.

### Task 3: The button and the live messages

**Files:**
- Modify: `crack-guild/src/cache.rs` (`QueueMessage`), `crack-core/src/commands/music/queue.rs`, `crack-core/src/handlers/track_end.rs` (`update_queue_messages`), `crack-core/src/utils.rs` (`forget_queue_message`, and the other queue-paging helper at ~440–490 if it shares the type), every caller of `update_queue_messages`
- Modify: `CHANGELOG.md`, `Cargo.toml` (workspace version `0.57.0`), `Cargo.lock`, `docs/` where `/playmode` is documented for users

**Interfaces — Consumes:** everything Tasks 1 and 2 produce.

**Interfaces — Produces:**

```rust
// crack-guild::cache
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueueMessageState { pub page: usize, pub form: QueueForm }
pub type QueueMessage = (Message, Arc<RwLock<QueueMessageState>>);
// crack-core: one function both /queue and the redraw use, so they cannot drift
pub(crate) async fn render_queue_message(data: &Data, guild: GuildId, entries: &[QueueEntry], state: QueueMessageState) -> (Rendered, QueueMessageState);
// returns the state with the page clamped to the current page count
```

Behaviour:
- `/queue` starts a message in `effective_queue_form(data, guild)`.
- `collapse` / `expand` flip that message's `form` and keep its `page`; paging buttons change `page` only (they do not appear in the collapsed form).
- `update_queue_messages` renders each tracked message in its own form. Blocks come from the guild's queue (`blocks()`); the position comes from the same playback read the now-playing card uses (see `read_card` / `progress_of` in `interface.rs`); when it cannot be read, use zero.
- Fix while here, because the toggle makes it reachable: `/queue` computes `num_pages` once before its button loop; recompute it from the refetched entries on every press.
- Changelog entry under a new `## v0.57.0 (2026-12-20)` → `### Added`, written for users: the collapsed view, the button, `/queueview` and `QUEUE_VIEW`. Run `python3 scripts/check_changelog.py` and `python3 scripts/check_waivers.py`.

- [ ] **Step 1: Tests first** (use the existing fake transport / `FakeReplies` patterns in `handlers/track_end.rs` and `messaging/test_support`):
  - `render_queue_message`: Full gives the full card + five buttons; Collapsed gives the collapsed card + one button; a page beyond the end is clamped in the returned state.
  - `a_redraw_keeps_each_message_in_its_own_form` — two tracked messages, one of each form, one `update_queue_messages` call, each edit carries its own form's buttons.
  - `expanding_returns_to_the_page_it_was_on` — state `{page: 2, Collapsed}` → toggle → `{page: 2, Full}`. Put the toggle in a small pure function (`fn pressed(state, id, num_pages) -> Option<QueueMessageState>`) and test every id plus an unknown one (`None`).
  - `/queue` starting form follows the setting (unit-test the function that picks the initial state).
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Full gate:** fmt; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; both python checks.
- [ ] **Step 5: Commit** `feat(queue): a collapsed queue view with a toggle button (v0.57.0)`.
