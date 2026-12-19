# Queue Gaps (v0.54.1) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the gaps v0.54.0 shipped with: the end of the queue is handled exactly once however the last track and a loading entry leave, autopause holds a track that was loading, the dashboard marks loading entries, and the skip reply is right when a loading entry remains.

**Architecture:** The queue itself decides, under its lock, when the end of the queue is owed, and announces it on the ordered announce channel it already uses for track ends. Commands no longer ask "did the queue run dry?" after the fact, so a dropped or cancelled reservation is covered the same way as a failed one.

**Tech Stack:** Rust workspace (`crack-music`, `crack-core`, `crack-web`, `crack-common`).

**Spec:** `docs/superpowers/specs/2026-12-19-queue-blocks-design.md` (this plan fixes defects against it; the rules below are the binding detail).

## Global Constraints

- Build and test with `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`.
- Before each commit: `cargo +nightly fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `python3 scripts/check_waivers.py`, `python3 scripts/check_changelog.py`. All clean.
- Typed serde only; no `serde_json::json!` or `Value` for data we own.
- A pending (loading) entry is never played, prepared, recorded or announced as a track.
- Lock order is unchanged: the queue's state mutex is never held across an `.await`.
- Every commit message ends with exactly these two lines and no other `Co-Authored-By`:
  `Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s`
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, tag, or open a PR. Work only on branch `fix/queue-end-gaps`.
- Changelog entries go under `## Unreleased`, written as release notes for server admins.

## Review Focus

- A track is skipped (not ended) as the last ready track while a `/play` is loading, and the load fails: the guild gets "Finished" or autoplay, once.
- The same, but the load fails before the skipped track's `Ended` event arrives: still once, not twice.
- A reservation dropped without `fill`/`fail` (cancelled command) after the last track ended: end-of-queue once, and no flag left behind for a later `/play`.
- A `/play` fails on a guild that was idle before it: nothing is announced (unchanged from v0.54.0).
- A track ends with nothing queued and a `/play` reserves a place before the handler runs, then fails: end-of-queue once.

---

### Task 1: The queue owes the end of the queue exactly once

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs` (state flag `dry`, `reconcile`, `on_event`, `fail_in`, `take_ran_dry`, `Announce`, `listen`)
- Modify: `crack-music/src/music/view.rs` (`TrackEnded`, `QueueListener`)
- Modify: `crack-core/src/handlers/track_end.rs` (`tracks_ended`, `after_lost_place`, `end_of_queue`)
- Modify: `crack-core/src/music/queue_logged.rs` (`lost_place` and its callers), and any other caller of `after_lost_place` / `take_ran_dry`

**Interfaces produced:**
- `TrackEnded` gains `pub left: Left`, where `pub enum Left { Nothing, Loading, Ready }` describes the queue at the moment, under the lock, the end was recorded: no entries; only pending entries (nothing playing); a ready entry is current.
- `QueueListener` gains `async fn ran_dry(&self) {}` (default no-op): the queue's last loading entry was lost after playback had stopped into it.
- `Announce::RanDry` carries it, in order with `Announce::Ended`.
- `GuildQueue::owe_end(&self) -> Owed`, `pub enum Owed { Marked, Playing, Empty }`: used by the track-end handler when an end recorded `Left::Nothing` but the live queue now has entries. Under the lock: only pending entries → set `dry`, `Marked`; a ready current → `Playing`; no entries → `Empty`.
- `take_ran_dry` and `TrackEndHandler::after_lost_place` and `queue_logged::lost_place` are deleted.

**Rules (the behaviour to build):**
1. `dry` means "playback stopped while loading entries remained; the end of the queue is owed if they are all lost". It is set in `reconcile` whenever the current entry goes from `Some` to `None` while `entries` is non-empty, whatever the cause (track end, skip, removal of the current entry). The line in `on_event` that sets it is removed. It is cleared when a current entry starts, and by `stop_all`.
2. When an entry is taken out and that leaves `entries` empty while `dry` is set (in `fail_in`, the `Reservation` drop path, and removal of a pending entry by position): clear `dry`; then, if `departing` is empty, send `Announce::RanDry`. If `departing` is non-empty an `Ended` is still due for a stopped track and it will report `Left::Nothing`, so nothing is sent.
3. `on_event(Ended)` computes `left` under the lock after its own reconcile, for both the front path and the `departing` path, and puts it in `TrackEnded`.
4. `listen` calls every listener's `ran_dry()` for `Announce::RanDry`, guarded like `tracks_ended`.
5. `tracks_ended` decides from the last track's `left`:
   - `Left::Ready` → now-playing, as today.
   - `Left::Loading` → if the live queue has a ready current, now-playing; otherwise return (the queue announces `RanDry` if the loads are lost). It never ends the queue here.
   - `Left::Nothing` → if the live queue is empty: end of queue as today. If it has entries, call `owe_end()`: `Marked` → return; `Playing` → now-playing; `Empty` → end of queue.
   The game check (`gp_is_active` → nothing) stays ahead of all of this, and so do autopause, the failure notice and the autoplay-off-on-error logic.
6. `ran_dry()` in `TrackEndHandler`: nothing if a game is active or the live queue has any entry; otherwise the same end-of-queue handling as `Left::Nothing`, seeded with `queue.last_played()`.
7. A `/play` that fails on a guild that was idle before it announces nothing.

- [ ] **Step 1: Write failing queue tests** in `guild_queue.rs`'s test module, replacing the `take_ran_dry` tests. Use the existing fake player and a recording `QueueListener`. Names and assertions:
  - `a_skip_into_a_failed_load_runs_dry_once`: one ready track playing, one reservation; `skip_current`; deliver the player's `Ended` for the skipped track; `fail` the reservation → listener saw one `tracks_ended` with `left == Left::Loading` and exactly one `ran_dry`.
  - `a_load_lost_before_the_skipped_track_ends_is_one_end`: same, but `fail` before delivering `Ended` → zero `ran_dry`, one `tracks_ended` with `left == Left::Nothing`.
  - `a_dropped_reservation_after_the_end_runs_dry_once`: track ends naturally with a reservation held; drop the `Reservation` → one `ran_dry`; a second reservation made and failed afterwards → still one.
  - `a_failed_load_on_an_idle_queue_is_silent`: reserve on an empty queue, fail → zero `ran_dry`, zero `tracks_ended`.
  - `a_filled_load_after_the_end_does_not_run_dry`: track ends with a reservation held; fill it → zero `ran_dry`; it ends → `left == Left::Nothing`.
  - `removing_the_last_loading_entry_runs_dry`: track ends with a reservation held; remove the pending entry by position → one `ran_dry`.
  - `owe_end_marks_a_loading_only_queue`: empty queue, reserve, `owe_end()` is `Marked`, fail → one `ran_dry`; on an empty queue `owe_end()` is `Empty`; with a ready current it is `Playing`.
- [ ] **Step 2: Run them; they fail to compile or fail.**
- [ ] **Step 3: Implement rules 1–4 and `owe_end`.**
- [ ] **Step 4: Rework `track_end.rs` per rules 5–6.** Keep `track_end_status` as a pure function; change its inputs to `(gp_active, left: Left, live: Live, autoplay)` where `pub enum Live { Empty, Loading, Ready }`, returning the existing `TrackEndStatus` plus a new `Owe` variant for the `owe_end()` case, and update its unit tests to cover every row of rule 5.
- [ ] **Step 5: Delete `after_lost_place`, `lost_place`, `take_ran_dry` and their call sites;** `resolve`'s match arm in `queue_logged.rs` keeps only `note_started`.
- [ ] **Step 6: Full checks from Global Constraints pass.**
- [ ] **Step 7: Changelog** under `## Unreleased` → `### Fixed`: the queue now says "Finished" (or autoplay continues) when the last track is skipped while a `/play` is still loading and that load then fails; a cancelled `/play` can no longer make a later failed `/play` announce "Finished" on an idle server.
- [ ] **Step 8: Commit** `fix(queue): the end of the queue is owed exactly once`.

### Task 2: Autopause holds a track that was loading; skip reply; dashboard marker; version

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs` (`set_paused`, `reconcile`, state)
- Modify: `crack-music/src/music/queue.rs` / `ops/playback.rs` only if a caller relies on `set_paused` returning `false` for a loading-only queue
- Modify: `crack-music/src/music/ops/skip.rs` (`Skipped`, `message`)
- Modify: `crack-web/src/view.rs`, `crack-web/src/page.rs` (and its template/markup, wherever queue rows are rendered)
- Modify: `Cargo.toml` (workspace version), `Cargo.lock`, `CHANGELOG.md`

**Rules:**
1. **Pause armed for a loading front.** `set_paused(true)` while nothing is current but entries exist records the intent (`hold: bool` in state) and returns `true`; `set_paused(false)` clears it. When `reconcile` starts a current entry and `hold` is set, it sends `Cmd::Pause` directly after that entry's `Cmd::Play`, sets `paused = true`, and clears `hold`. `hold` is also cleared by `stop_all` and whenever `entries` becomes empty. With nothing current and no entries, `set_paused` still returns `false`. User-facing `/pause` behaviour on a queue with a playing track is unchanged; if `/pause` is refused today as "nothing playing" for a loading-only queue by a check outside `set_paused`, leave that check alone.
2. **Skip reply.** `Skipped` gains `pub loading: bool`: after the skip, the queue's current entry exists and is pending. `message()`: `now: Some` → `SkipTo` as today; `None` with `loading` → `CrackedMessage::Skip`; `None`, not loading, `count > 1` → `SkipAll`; else `Skip`.
3. **Dashboard.** A pending entry's row on the web dashboard queue shows the text `loading…` where its title would be (same wording the Discord queue uses; find it in `crack-common` and reuse the constant if it is reachable from `crack-web`, otherwise use the same literal), carries the CSS class `loading`, and shows no duration and no link. The view struct gets a typed `pending: bool` field fed from `QueueEntry.pending`.
4. **Version** `0.54.0` → `0.54.1` in the workspace `Cargo.toml` (and `Cargo.lock` via a build); rename `## Unreleased` to `## v0.54.1 (2026-12-19)` and add a new empty `## Unreleased` above it.

- [ ] **Step 1: Failing tests.**
  - `guild_queue.rs`: `a_pause_during_loading_holds_the_track`: track ends with a reservation held; `set_paused(true)` returns `true`; fill → the fake player received `Play` then `Pause` for that entry and `is_paused()` (or the state's equivalent reader) is true. `a_resume_during_loading_lets_it_play`: same but `set_paused(false)` before the fill → no `Pause`. `a_pause_on_an_empty_queue_is_refused`: returns `false`.
  - `skip.rs`: `skip_reply_with_a_loading_entry_left_is_not_skip_all`: `Skipped { now: None, count: 3, loading: true, .. }.message()` is `CrackedMessage::Skip`; with `loading: false` it is `SkipAll`.
  - `crack-web`: a render test that a queue with one pending entry produces a row containing `loading…` and class `loading`, and no `href` for that row.
- [ ] **Step 2: Run; they fail.**
- [ ] **Step 3: Implement rules 1–3.**
- [ ] **Step 4: Changelog** `### Fixed` lines for: autopause now holds a track that was still loading when the previous one ended; `/skip` no longer says it skipped everything while a track is still loading; the dashboard queue marks a loading track.
- [ ] **Step 5: Version bump (rule 4).**
- [ ] **Step 6: Full checks from Global Constraints pass.**
- [ ] **Step 7: Commit** `fix(queue): autopause for loading tracks, skip reply, dashboard marker (v0.54.1)`.
