# Lookup backend seam Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every `/play` lookup goes through one `Backend` trait that takes plain data and knows nothing of Discord, with today's lookup chain as its first implementation and no change in behaviour.

**Architecture:** `crack-music` gains `music::lookup`: a request type, a result type and the `Backend` trait. `LocalBackend` is today's chain (`ct_client`, then `get_track_source_and_metadata`, then the Lavalink rescue) moved out of `crack-core/src/music/queue_logged.rs` and freed of the command context. `MusicData` holds `Arc<dyn Backend>`. The `/play` paths call it and do the Discord-side work themselves: the rescue notice and the play-log write.

**Tech Stack:** Rust, tokio, `serenity::async_trait` (as `Player` and `NodeApi` use).

**Spec:** `docs/superpowers/specs/2026-12-19-resolver-service-design.md`, section "Backend trait" (on branch `docs/resolver-service-design`, PR #711). The owner asked on 2026-12-19 for this seam to be built first, before the resolver scheduler. The scheduler plan (`2026-12-19-resolver-service.md`, same PR) follows this one.

## Rulings made while planning (to tell the owner)

1. The result carries an optional in-process `Warm` input, so the trait's output is not fully "plain data". A remote backend returns none. Cost: none now; a remote backend's tracks start from the link.
2. No wire format. `QueryType` holds a songbird `YoutubeDl` and a serenity `Attachment`, so it cannot simply derive serde; a remote backend will need its own wire form of the query.
3. The rescue notice is sent by the command, at most once per `/play`. Today a list would send it once per rescued track. Cost: a list with several rescued tracks says so once.
4. Only the `/play` paths in `queue_logged.rs` move to the backend. Autoplay, the guessing-game clip and the dashboard add keep their direct calls.

## Global Constraints

- No behaviour change a user can see, other than ruling 3. Reply strings, the order of attempts (`ct_client` → `get_track_source_and_metadata` → Lavalink rescue for the back; `get_track_source_and_metadata` only for the front), log lines and every existing metric (`track_resolved`, `track_failed`, one resolve counted per user track over both attempts' wall time) stay as they are.
- The trait and its types name no poise or command-context type. Ids (`UserId`, `GuildId`) are allowed.
- Typed serde only; no `serde_json::json!`/`Value` for owned data.
- No queue lease or state lock held across a lookup.
- Build env: `CARGO_TARGET_DIR=/home/lothrop/.cache/cargo-target-bfd AWS_LC_SYS_USE_SYSTEM=0`. Before each commit: `cargo +nightly fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `python3 scripts/check_changelog.py`, `python3 scripts/check_waivers.py`.
- Commit trailer, exactly these two last lines and no other `Co-Authored-By`:
  `Claude-Session: https://claude.ai/code/session_017zqkE9nEBf8vxh1Vm3zf6s`
  `Co-Authored-By: Claude & Lothrop (cycle.five@proton.me)`
- Do not push, tag or open a PR.

## Review Focus

- A lookup the first resolver fails and the fallback recovers: still one `track_resolved` with outcome ok, no `track_failed`.
- Both resolvers fail and the node takes it: the track queues as a Lavalink-only link, the notice is sent, and the user sees no error.
- Both fail and no node is configured: the user gets the same error text as before.
- The play log gets exactly one row per queued track, with the same user id and username as before, and none for a track whose place was removed.
- A file attachment and a search-text query (`PlayLink::Direct`, `PlayLink::Search`) still play.

---

### Task 1: The trait, its types, the local backend

**Files:**
- Create: `crack-music/src/music/lookup.rs`
- Modify: `crack-music/src/music/mod.rs` (`pub mod lookup;`; `pub backend: Arc<dyn lookup::Backend>` on `MusicData`, set to `LocalBackend` wherever `MusicData` is built, including test builders)
- Modify: `crack-core/src/music/queue_logged.rs` only to move code out (metrics helpers `source_of`, `note_resolve`, `note_resolve_attempts`, `lavalink_link` go with the chain if the chain needs them; re-export or import them back so this task leaves `queue_logged.rs` compiling and behaving as before)

**Interfaces:**
- Produces, in `crack_music::music::lookup`:
  - `pub enum For { Back, Front }` — which chain: `Back` is the three-step chain, `Front` is `get_track_source_and_metadata` only.
  - `pub struct Lookup { pub query: QueryType, pub at: For }` — who asked is the caller's business; the backend neither receives nor echoes it.
  - `pub enum Via { Client, Fallback, Node }` — which step answered (`ct_client`; `get_track_source_and_metadata`; the Lavalink node).
  - `pub struct Found { pub source: PlaySource, pub metadata: Option<AuxMetadata>, pub via: Via }` — what a lookup produces. The caller makes the queue entry (`new_track(source, metadata, Some(user))`) and the play-log write (`queue_metadata_write`, only when `metadata` is `Some`, under the author's id and `author().name`). There is no `PlayLogLine`.
  - `pub enum LookupError { Failed(CrackedError), TimedOut, Unavailable(String) }` with `Display` giving today's user-facing text and `From<LookupError> for CrackedError`.
  - `#[async_trait] pub trait Backend: Send + Sync { async fn resolve(&self, lookup: Lookup) -> Result<Found, LookupError>; }`
  - `pub struct LocalBackend { .. }` with `LocalBackend::new(ct_client: CrackTrackClient<'static>) -> Self`; it reads the Lavalink node through `lavalink::active()` as today.
  - `#[cfg(any(test, feature = "<the crate's existing test-support feature, if any>"))] pub struct ScriptedBackend` — answers per query label from a table, with an optional delay per label, and records the lookups it was asked for in order. If the crate has no test-support feature, make it `pub` under `#[cfg(test)]` here and say in the report how `crack-core` tests should get one (Task 2 needs it).
- The error returned when every step fails is the same value the chain returns today (the fallback's error).

- [ ] **Step 1: Failing tests** in `lookup.rs`, against `LocalBackend` with fakes for its three steps (put each step behind a private seam inside `LocalBackend` — e.g. a small private trait or boxed closures — so no test touches the network):
  - `the_client_answers_first_and_nothing_else_is_asked` → `Via::Client`.
  - `a_failed_client_falls_back` → `Via::Fallback`, the track's link and log line come from the fallback.
  - `both_failing_asks_the_node_for_a_youtube_video_link` → `Via::Node`, link is `PlayLink::Lavalink`.
  - `both_failing_on_a_search_or_playlist_never_asks_the_node` → the fallback's error.
  - `both_failing_with_no_node_returns_the_fallbacks_error`.
  - `the_front_chain_is_the_fallback_only` (`For::Front`).
  - `one_resolve_is_counted_over_both_attempts` (metrics recorder as the existing `metrics_tests` use): fallback recovered → one ok, no failure; both failed → one error with the fallback's reason.
  - `the_log_line_carries_the_requesting_user_and_name` for the `Client` and `Fallback` results.
  - `ScriptedBackend` answers, delays and records as described.
- [ ] **Step 2: Run** `cargo test -p crack-music lookup`; they fail.
- [ ] **Step 3: Implement.** Move the chain; do not rewrite it. Keep the 🪤 comments that travel with the moved lines.
- [ ] **Step 4: Run** the full checks; all pass, including the untouched `queue_logged` tests.
- [ ] **Step 5: Commit** `refactor(lookup): a Discord-free backend trait over the lookup chain`.

### Task 2: `/play` calls the backend

**Files:**
- Modify: `crack-core/src/music/queue_logged.rs` (`resolve_back`, `resolve_front`, `rescue_on_lavalink`, `ready_query`'s use on the `/play` paths, `queue_into`, `reserve_and_resolve`, the list loader's `resolve` closure and `load_list`'s seam, `Resolution`)
- Modify: `crack-core/src/music/query_modes.rs` / `crack-core/src/commands/music/doplay.rs` only as the signatures above require
- Modify: `CHANGELOG.md`, `Cargo.toml` (`0.55.2`), `Cargo.lock`

**Interfaces:**
- Consumes: Task 1's `Backend`, `Lookup`, `For`, `Found`, `Via`, `LookupError`, `ScriptedBackend`; `MusicData.backend`.
- Produces: no new public API. `load_list` takes `&dyn Backend` in place of its `resolve` closure (one seam, not two). `resolve_back`, `resolve_front`, `rescue_on_lavalink` and `Resolution` are deleted from `crack-core` if nothing else uses them; `ready_query` stays if another caller needs it.

- [ ] **Step 1: Failing tests**
  - `a_single_play_asks_the_backend_once_with_the_authors_id_and_name`.
  - `a_node_rescue_sends_the_notice_once` (single track, `Via::Node`).
  - `a_list_with_several_rescued_tracks_sends_the_notice_once`.
  - `the_play_log_gets_one_line_per_queued_track_and_none_for_a_removed_place` (list, one place removed mid-lookup).
  - The existing loader tests (`reserve_tests`, the v0.55.0 list tests) pass rewritten onto `ScriptedBackend`, each keeping its assertions.
- [ ] **Step 2: Run** them; they fail.
- [ ] **Step 3: Implement.** The command works out the username once per `/play` (`user_id_to_username_or_default`), builds `Lookup`s, calls `data.backend.resolve`, writes the play log from `found.log` through `queue_metadata_write` only for a place still wanted, and sends the rescue notice (text and `LAVALINK_DONATE_URL` handling unchanged) the first time a result is `Via::Node`.
- [ ] **Step 4: Changelog** `## v0.55.2 (2026-12-19)`, `### Changed`: no behaviour change except that a list with several tracks rescued by the Lavalink node now says so once; internally, lookups go through one backend interface. Bump the workspace version to `0.55.2`.
- [ ] **Step 5: Run** the full checks; all pass.
- [ ] **Step 6: Commit** `refactor(play): lookups go through the backend seam (v0.55.2)`.
