# Play-next playlists and one queue message per server — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix playlists queued with `mode:next` / `/playnext` (filed under "Autoplay", and looked up all at once outside the bot-wide limit), and keep one live queue message per server so redraws stay cheap.

**Architecture:** Task 1 gives the existing list loader (`load_list`) a place (`Back` or `Next`) and routes play-next lists through it, deleting the old bulk path. Task 2 makes a new `/queue` replace the server's previous queue message, keeps one queue listener per server, and lets at most one redraw run per server at a time.

**Tech Stack:** Rust workspace (poise/serenity/songbird).

**Spec:** none written; this plan is the spec. Evidence from the live run on 2026-12-20 (v0.57.0): a 166-track `/playnext` playlist showed in the turn order as "Autoplay 02/164" and ran 164 lookups inside 10 s against a limit of 4; with four `/queue` messages open and several playlists loading, queue redraws took 1 to 8.8 s each.

## Global Constraints

- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`.
- Before every commit: `cargo +nightly fmt --all`; `cargo clippy --workspace --all-targets -- -D warnings` clean; tests of the crates touched pass.
- Typed serde only: no `serde_json::json!` / `serde_json::Value` for data we own.
- The bot never looks tracks up outside the resolver (`data.resolver.run`) on a `/play` path.
- No lock (guild cache mutex, a message's state lock, the queue lease) is held across a Discord HTTP call or a lookup.
- TDD: tests first, seen failing.
- Every commit message ends with exactly these two lines and no other `Co-Authored-By`:
  ```
  Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s
  Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)
  ```
- Do not push, open PRs, or touch anything outside this working tree.

## Review Focus

- A play-next playlist into an empty queue, and into a queue where the requester already has a playlist (round robin: in front of their own lane, never ahead of the current track or of other people's turns).
- `/stop` or `/leave` while a play-next playlist is loading ends it quietly, as for a back playlist.
- A second `/queue` while the first message's button loop is still alive: the old loop ends, and it must not mark the NEW message expired or forget it.
- The old queue message was already deleted by a moderator: `/queue` still works.
- Redraw requests arriving while one is in flight: exactly one more redraw runs afterwards, showing the latest queue; none is lost, none piles up.

---

### Task 1: Play-next playlists go through the list loader

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs` (`GuildQueue::reserve_many`), `crack-music/src/music/ops/reserve.rs` (`reserve_many`), `crack-core/src/music/queue_logged.rs` (`ListJob`, `load_list`, the `queue_keyword_list_*` entry points, delete `queue_query_list_offset` and what only it used, the pinned-surface test), `crack-core/src/music/query_modes.rs` (the `Mode::Next` arms for `PlaylistLink` and `KeywordList`), `crack-core/src/music/mod.rs` (re-exports), `CHANGELOG.md`

**Interfaces — Produces:**

```rust
// crack-music
pub(crate) fn reserve_many(self: &Arc<Self>, owner: Requester, label: String, labels: Vec<String>, at: Place) -> Vec<Reservation>;
// Place::Next: the block goes where a single `reserve(.., Place::Next)` would put its place
// (`st.slot(1, owner)`), in list order; each Reservation carries `at`.
pub async fn reserve_many(guard: &QueueGuard, owner: Requester, label: String, labels: Vec<String>, at: Place) -> Vec<Reservation>; // ops; records `add_at(at)`
// crack-core
struct ListJob<'a> { /* existing fields */ at: Place }
pub async fn queue_keyword_list_next(ctx, queries: Vec<QueryType>, reply: &poise::ReplyHandle<'_>, trace: &mut PlayTrace) -> Result<(), Error>;
// same as queue_keyword_list_back with `at: Place::Next`; share one private body.
```

Behaviour:
- `Mode::Next` + `KeywordList` (Spotify and similar) and `Mode::Next` + `PlaylistLink` (a YouTube playlist) both call `queue_keyword_list_next`. Each lookup's `Lookup.at` is the `For` value a single play-next lookup uses.
- The reply, the redraws, the play-log line per found track, the rescue notice, `/stop`/`/leave` cancellation and the play-mode setting are exactly the back list's.
- `queue_query_list_offset` has no callers left: delete it, the helpers only it used, and update the pinned-surface test and any doc comment that names it. If something else still needs one of those helpers, keep the helper.
- CHANGELOG, under `## Unreleased` → `### Fixed`: a playlist queued to play next was filed under "Autoplay" instead of the person who asked, so it took Autoplay's turns in round robin; and it looked every track up at once instead of a few at a time like other playlists.

- [ ] **Step 1: Tests first.** In `guild_queue.rs`: `reserve_many` with `Place::Next` in linear mode lands directly after the current entry in list order; in round robin with another owner queued it lands in front of the owner's own lane and after the current entry; into an empty queue the first place is the current entry; the block's owner is the owner given. In `queue_logged.rs` `list_tests`: a next list is owned by the requester (`blocks()[..].owner == Requester::User(USER)`, never `Auto`) and each entry's requester is the user; a next list never has more than the limit of lookups in flight (reuse the `Probe` max-in-flight pattern); a next list plays in list order ahead of an existing back list of the same owner; `stop` ends a next load at once.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: `cargo test -p crack-music -p crack-core` passes; fmt; clippy.**
- [ ] **Step 5: Commit** `fix(play): a play-next playlist belongs to its requester and uses the lookup limit`.

### Task 2: One queue message per server

**Files:**
- Modify: `crack-guild/src/cache.rs` (`queue_messages`), `crack-core/src/commands/music/queue.rs`, `crack-core/src/handlers/track_end.rs` (`update_queue_messages`, `ModifyQueueHandler`), `crack-core/src/utils.rs` (`forget_queue_message`), `CHANGELOG.md`, `Cargo.toml` (workspace version `0.58.0`), `Cargo.lock`

Behaviour:
- A server has at most one live queue message. `/queue` posts the new message first, then takes the previous one out of the tracking and deletes it from the channel (a failed delete — already gone, no permission — is logged at debug and otherwise ignored). The effect for users: `/queue` moves the queue to the bottom of the chat.
- The previous message's button loop ends promptly when it is replaced (give each tracked message a cancel signal; do not wait for the 15-minute collector timeout). A loop that ends because it was replaced does NOT edit its message to "expired" and does NOT remove the tracking entry (it is the new message's now). A loop that ends by timeout does both, but only if the tracked message is still its own.
- `/queue` currently calls `own_queue.add_listener(ModifyQueueHandler { .. })` on every invocation. Find out whether listeners accumulate (read `add_listener` and how listeners are dropped); if they do, make it one per server's queue, added once. Say what you found in the report.
- At most one redraw of a server's queue message runs at a time. A redraw requested while one is in flight does not start a second; it marks the server dirty, and when the in-flight one finishes exactly one more runs with the queue as it is then. Callers (`update_queue_messages` and its callers, the list loader's `redraw`) keep their signatures as far as possible; a caller whose request was folded into the trailing redraw returns without waiting for it.
- `QueueMessage`'s per-message `{ page, form }` state and the press/redraw guard added in v0.57.0 keep working.
- CHANGELOG: rename `## Unreleased` to `## v0.58.0 (2026-12-20)` (keeping Task 1's Fixed entry in it) with `### Changed`: `/queue` now keeps one queue message per server — running it again removes the previous one and posts a fresh one at the bottom; and the queue message is redrawn at most once at a time, so it keeps up while several playlists load. Leave a new empty `## Unreleased` above, as the file's header describes. Run `python3 scripts/check_changelog.py` and `python3 scripts/check_waivers.py`.

- [ ] **Step 1: Tests first** (fake transport patterns already in `handlers/track_end.rs` tests and `messaging/test_support`): replacing a tracked message deletes the old one through the transport and leaves exactly one tracked; a failed delete still leaves the new one tracked; a replaced loop's exit leaves the new message tracked and un-expired (test the pure decision function that picks what a finished loop does: `Replaced` → nothing, `TimedOut` and still current → expire + forget, `TimedOut` but superseded → nothing); redraw coalescing — with one redraw held in flight, three more requests cause exactly one further redraw, and it renders the latest entries.
- [ ] **Step 2: Run, see them fail.**
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Full gate:** fmt; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; both python checks.
- [ ] **Step 5: Commit** `feat(queue): one queue message per server, redrawn once at a time (v0.58.0)`.
