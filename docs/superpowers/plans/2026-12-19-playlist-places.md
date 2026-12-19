# Playlist places Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A `/play` of a list puts every track in the queue at once as a loading place, says "Queued N tracks." once, and fills each place as its lookup lands.

**Architecture:** The queue already holds single loading places (`reserve`/`fill`/`fail`, v0.54). This adds `reserve_many`: one block, N pending entries. The list loader in `crack-core` reserves the whole list under one lease, then resolves the queries in order with a configurable number in flight and settles each place as its result arrives. Batches and the progress counter are deleted.

**Tech Stack:** Rust, tokio, futures `StreamExt::buffered`, serenity/poise.

**Spec:** This document's Design section is the spec (owner approved "approach A" and "configurable default of 4" on 2026-12-19). It extends `docs/superpowers/specs/2026-12-19-queue-blocks-design.md`.

## Design

### Why
Today a list is loaded as: first track alone, then batches of 24, with the reply edited only at a batch boundary. Users see counts like 1, 25, 27, tracks are invisible in the queue until their batch lands, and tracks that fail to resolve vanish silently.

### Behaviour
1. Keyword lists (a Spotify/Deezer listing, `Mode::End`, and the searches of `mode_rest`): once the listing is known, all N tracks enter the queue as pending entries of ONE block, in order, at the back. Each is labelled with its query text.
2. The reply is edited once, right after the reservation: `Queued N tracks.` No counter follows.
3. Lookups run in list order with `resolve_concurrency` in flight (default 4). Results are applied **in list order** (`buffered`, not `buffer_unordered`): the queue plays the first ready entry, so filling out of order would play a list out of order.
4. A lookup is not started for a place that is no longer pending (removed, skipped, `/stop`). When none of the load's places is pending any more, the load ends.
5. A track that cannot be found gives up its place (`fail`). Its label is collected.
6. When the load ends, the reply's final text is:
   - all found: `Queued N tracks.`
   - some missing: `Queued K of N tracks. Couldn't find: A, B, C` (at most 5 labels, then ` and M more`)
   - none found: the command fails with `CrackedError::Other("None of the tracks could be found")` and the placeholder is discarded as any failed `/play` is.
7. YouTube playlists (`queue_resolved_list_back`): every track is already resolved, so all are inserted in one call as one block and the reply says `Queued N tracks.` No chunk loop.
8. The queue message (`update_queue_messages`) is redrawn after the reservation, then at most once every 3 seconds while places fill, and once at the end.
9. A game that takes over playback mid-load (`PlayedInto::GameInProgress` / a refused lease) ends the load with `CrackedError::GameInProgress`; the unfilled places are given up by their reservations' drop.

### Setting
`resolve_concurrency`: how many lookups one list load keeps in flight. `resolve_concurrency` in `cracktunes.toml` or `RESOLVE_CONCURRENCY` in the environment, read exactly as `playlist_limit` / `PLAYLIST_LIMIT` is (`crack-cli/src/main.rs`). Default 4. Values below 1 become 1; above 16 become 16. It is per load, not bot-wide. `crack_testing::RESOLVE_CONCURRENCY` (8) stays for the callers this plan does not touch.

### Non-goals
- `Mode::Next` lists (`queue_query_list_offset`) and the playlist listing fetch itself: unchanged.
- Lazy lookups (resolve only what is about to play). The loader takes the number in flight as a parameter so this can come later.
- A bot-wide lookup limit across loads.
- Showing the playlist's name in the reply.

## Global Constraints

- Typed serde only; no `serde_json::json!`/`Value` for owned data.
- The queue's state lock is never held across an `.await`.
- No pending entry is ever played, prepared or recorded (existing invariant; keep its tests green).
- Exact reply strings: `Queued {n} tracks.`, `Queued {k} of {n} tracks. Couldn't find: {labels}`, ` and {m} more`, `None of the tracks could be found`.
- Default `resolve_concurrency` 4, clamp 1..=16, env `RESOLVE_CONCURRENCY`, toml key `resolve_concurrency`.
- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`. Before each commit: `cargo +nightly fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `python3 scripts/check_changelog.py`, `python3 scripts/check_waivers.py`.
- Commit trailer, exactly these two last lines and no other `Co-Authored-By`:
  `Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s`
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, tag or open a PR.

## Review Focus

- A list queued into an idle bot: track 1 must play first even if track 2's lookup returns first.
- `/stop` (or removing every place) mid-load: no further lookups start, the command returns, nothing is left pending.
- Round-robin with another person's ready track while the list is still loading: their track plays; the list's pending places do not block it.
- The first track of the list cannot be found: the list still plays from the next one, and the label is in the closing reply.
- A paid shop play of a list where nothing resolves is refunded (`play_outcome` says `NothingQueued`); where at least one resolves it is kept.

---

### Task 1: `reserve_many` and `is_pending` in the queue

**Files:**
- Modify: `crack-music/src/music/guild_queue.rs` (next to `reserve`, ~line 646; tests in its `tests` module)
- Modify: `crack-music/src/music/ops/` (the file that defines `ops::reserve`; add `ops::reserve_many` beside it)

**Interfaces:**
- Produces:
  - `GuildQueue::reserve_many(self: &Arc<Self>, owner: Requester, label: String, labels: Vec<String>) -> Vec<Reservation>` — one new block (`label`, `owner`, `loading: false`), one pending entry per element of `labels` titled with it, placed together where `Place::Back` puts a block (`st.slot(st.entries.len(), owner)`), in order. Every `Reservation` has `at() == Place::Back` and the same `block()`. One `sync_turns` and one `reconcile` for the whole call. Empty `labels` returns an empty vec and creates no block.
  - `GuildQueue::is_pending(&self, id: Uuid) -> bool` — an entry with that id exists and is not ready. `pub`.
  - `ops::reserve_many(guard: &QueueGuard, owner: Requester, label: String, labels: Vec<String>) -> Vec<Reservation>` (async if `ops::reserve` is) — same lease and audit behaviour as `ops::reserve`, writing one audit row per place the way `ops::reserve` writes one.

- [ ] **Step 1: Write failing tests** in `guild_queue.rs` `tests`:
  - `a_list_reserves_one_block_of_pending_places_in_order`: `reserve_many(user(1), "3 tracks".into(), vec!["a","b","c"])` → `q.len() == 3`, all entries `pending`, titles `a,b,c` in order, `q.blocks().len() == 1`, the three `block()` ids equal, nothing sent to the player (`play_of(calls)` empty).
  - `a_list_plays_its_first_filled_place_and_never_a_pending_one`: fill the first → exactly one play, of that id; then `skip_current` with the others still pending → no second play.
  - `dropping_every_reservation_leaves_no_entry_and_no_block`.
  - `round_robin_plays_another_owners_ready_track_while_a_list_loads`: mode `RoundRobin`, `reserve_many` by user 1, `push_by(user(2), ["x"])` → `x` plays.
  - `is_pending_follows_fill_and_removal`: true after reserve; false after `fill`; false after `remove_by_id`; false for an unknown id.
  - `an_empty_list_reserves_nothing`.
- [ ] **Step 2: Run** `cargo test -p crack-music guild_queue` — the new tests fail to compile.
- [ ] **Step 3: Implement** `reserve_many`, `is_pending`, `ops::reserve_many`. Share the per-entry construction with `reserve` rather than copying it.
- [ ] **Step 4: Run** the full checks from Global Constraints; all pass.
- [ ] **Step 5: Commit** `feat(queue): reserve a whole list as loading places`.

### Task 2: The list loader, the reply, and the setting

**Files:**
- Modify: `crack-core/src/music/queue_logged.rs` (`queue_keyword_list_back`, `queue_resolved_list_back`, `PlayTrace`, delete `QUEUE_BATCH_SIZE`, `PROGRESS_EDIT_INTERVAL`'s batch use, `progress_line`, `show_progress`, `show_queued_at_once`, `queued_at_once_line` and their tests once unused)
- Modify: `crack-core/src/commands/music/doplay.rs` (`fill_search_reply`: use the list outcome for the reply text)
- Modify: `crack-core/src/music/query_modes.rs` (pass `trace` to the two list functions)
- Modify: the `BotConfig` type that owns `get_playlist_limit`, and `crack-cli/src/main.rs` (env read)
- Modify: `crack-testing/src/lib.rs` only if a single-query resolve with the same fallback and metrics as `resolve_track_many_observed` is not already public
- Modify: `CHANGELOG.md`, `Cargo.toml` (workspace version `0.55.0`), `Cargo.lock`

**Interfaces:**
- Consumes: Task 1's `ops::reserve_many`, `GuildQueue::is_pending`; existing `settle`/`queue_into`, `label_of`, `truncate_label`, `note_resolve`, `note_started`, `send_resolved_metadata_write_msgs`, `update_queue_messages`.
- Produces:
  - `BotConfig::get_resolve_concurrency(&self) -> usize` (default 4, clamped 1..=16) and `resolve_concurrency: Option<usize>` in the config, env `RESOLVE_CONCURRENCY` parsed by a pure `resolve_concurrency_from_env_value(raw: Option<&str>) -> Result<Option<usize>, _>` mirroring `playlist_limit_from_env_value`.
  - `pub struct ListOutcome { pub queued: usize, pub total: usize, pub missing: Vec<String> }` and `PlayTrace.list: Option<ListOutcome>` (`PlayTrace` loses `Copy`; fix its users).
  - `fn list_reply_line(outcome: &ListOutcome) -> String` — pure, the strings in Design 6.
  - `queue_keyword_list_back(ctx, queries, reply, trace)` and `queue_resolved_list_back(ctx, tracks, label, reply, trace)` set `trace.list`.

- [ ] **Step 1: Write failing tests**
  - `list_reply_line`: `{27,27,[]}` → `Queued 27 tracks.`; `{25,27,["A","B"]}` → `Queued 25 of 27 tracks. Couldn't find: A, B`; 7 missing of 10 → five labels then ` and 2 more`.
  - Config: default is 4; `0` → 1; `99` → 16; toml `resolve_concurrency = 6` → 6; env value `"3"` → `Some(3)`; `"x"` is an error.
  - Loader, against the fakes the existing `reserve_tests` / `progress_tests` use, with a resolver whose per-query delay and result are scripted. Put the resolve step behind a small seam (a closure or trait the loader takes) so these run without network:
    - `a_list_is_in_the_queue_before_any_lookup_returns`: after the reservation and before any resolver result, the queue holds N pending entries and the reply was edited to `Queued N tracks.`.
    - `places_fill_in_list_order_even_when_a_later_lookup_returns_first`: track 2 resolves before track 1 → the only play request is track 1's id.
    - `a_missing_track_gives_up_its_place_and_is_named`: the first query fails → `ListOutcome { queued: N-1, total: N, missing: [label1] }`, queue holds N-1 ready entries.
    - `no_more_lookups_start_after_stop`: `stop_all` after the first fill → the resolver is asked for at most `concurrency` further queries, the function returns, no pending entry remains.
    - `never_more_than_the_setting_in_flight`: with concurrency 2 the resolver never sees 3 unfinished calls.
    - `nothing_found_is_an_error`.
  - `fill_search_reply`'s reply builder: with `trace.list = Some(..)` the description is `list_reply_line`'s text.
- [ ] **Step 2: Run** them; they fail.
- [ ] **Step 3: Implement.** Keyword lists: clear the autoplay buffer, take the lease, `ops::reserve_many` with the labels from `label_of`, drop the lease, edit the reply, redraw the queue message; then `futures::stream::iter(queries.zip(reservations)).map(|(q, r)| async { if !queue.is_pending(r.id()) { skipped } else { resolve(q) } }).buffered(n)`, settling each result through the same path a single reserved track uses (`settle`), so metrics, the metadata write and audit rows match. Stop when no place of this load is pending. Resolved lists: one `ListLoad::add` (or the direct insert it wraps) of all tracks, one redraw, `trace.list` set.
- [ ] **Step 4: Changelog** under `## Unreleased` → rename to `## v0.55.0 (2026-12-19)` with a new empty `## Unreleased` above, `### Changed`: a list's tracks appear in the queue at once as loading places and the reply says `Queued N tracks.` once; tracks that cannot be found are named; `resolve_concurrency` / `RESOLVE_CONCURRENCY` (default 4, was a fixed 8). Bump the workspace version to `0.55.0`.
- [ ] **Step 5: Run** the full checks from Global Constraints; all pass.
- [ ] **Step 6: Commit** `feat(play): a list takes its places at once and fills them as lookups land (v0.55.0)`.
