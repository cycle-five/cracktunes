# Track resolver service — design

Status: approach and the three questions below decided by the owner on
2026-12-19. Nothing here is built.

## Why

A track lookup ("resolve") turns what a person typed into something the bot
can queue: a link and its title, artist and length. Today a lookup is a
function call inside whichever command started it. After v0.55.0 the *places*
are visible (every track of a list is a loading entry in the queue), but the
*work* is not:

- Nothing lists the lookups that are running, waiting or done, for whom, or
  since when. A block of loading places looks the same whether its loader is
  working, stuck or dead.
- The limit on lookups in flight is per list (`resolve_concurrency`, default
  4). Three people loading lists is 12 at once, plus single plays. Nothing
  bounds what the bot as a whole sends to YouTube.
- A lookup cannot be cancelled, retried or moved up from outside its command.
  The only way to stop one person's 300-track load is `/stop` for everyone.
- Timings exist only as Prometheus counters (`track_resolved`). No record of
  an individual lookup survives it.
- A lookup dies with its `/play`. A list's remaining work is an iterator
  inside the command's future.

The owner asked (2026-12-19) for "a track resolution service that has an
internal representation of resolves done, currently running, to do, timings,
how the requests are grouped by user, by guild", and whether this seam is a
place for a separate microservice.

## What a lookup produces (this decides the microservice question)

Read from the code on master at v0.55.0:

- A resolved track is a `PlayLink` (a watch URL, a file URL, search text, or a
  Lavalink-only link) plus metadata. That is plain data.
- It may also carry a `Warm`: an in-process songbird input the player may use
  once in place of the link. It is an optimisation. Without it the player
  starts from the link.
- **The audio stream is not fetched at lookup time.** songbird (yt-dlp inside
  the bot) or the Lavalink node fetches it when the track starts. The
  IP-bound, signed stream address therefore never crosses this seam.

So a lookup's result does not have to be produced by the connection that
plays it. A lookup made elsewhere, from another address, is usable. The only
thing lost by going out of process is the `Warm` input.

## Two things that are easy to merge and should not be

1. **The scheduler**: jobs, who asked, which guild, which block and place,
   order, priority, limits, cancel, retry, records.
2. **The backend**: the thing that actually asks YouTube (rusty_ytdl, then
   yt-dlp, then `ready_query`, then the Lavalink rescue).

They have opposite needs. The scheduler needs to know the queue (which place
is nearest to playing, which block was removed), which lives in the bot. The
backend needs the YouTube-facing equipment (current yt-dlp, PoToken, account,
residential address), which already lives on the Lavalink node.

## Approaches

**A. Scheduler in the bot, backend behind a trait (recommended).**
The scheduler is a per-process service in `crack-music`. The backend is a
trait whose input and output are plain typed data. Backend 1 is today's
in-process chain, unchanged. The trait is written so a remote backend can be
added later without touching the scheduler or its clients.
- For: the scheduler sits next to the queue it prioritises for; no new
  deployment; no new way for `/play` to fail; every benefit in "Why" is
  delivered by the scheduler alone.
- Against: each bot (CrackTunes, TuneTitan) keeps its own limit and its own
  records. Nothing is shared between them.

**B. A separate resolver microservice now.**
One service, used by both bots, owning scheduler and backend.
- For: one YouTube-facing budget and one cache for both bots; yt-dlp updates
  without a bot release.
- Against: priorities and cancels depend on queue state, so the bot must
  stream that state to the service, or the service schedules blind. `/play`
  gains a network dependency for every track. A second repo, deploy and
  version to keep in step. All of that to share state between two bots, one
  of which is a beta.

**C. Use the Lavalink node as the remote backend.**
The node already answers `loadtracks` (search and link → metadata), already
has the account, PoToken and residential address, and both bots can already
reach it. It is a resolver microservice we already run.
- For: no new service. The equipment that wins the YouTube fight is used for
  lookups too.
- Against: it resolves and searches; it has no job model, no grouping, no
  priority. It is a backend, not a scheduler. Search through a signed-in
  account also spends that account's reputation.

**Recommendation:** A now, with the backend trait shaped so that C is
"backend 2" when wanted (first as a fallback, as the rescue already is for
links). B is not worth its cost today. If sharing between bots becomes the
goal, a shared *cache* (query → link + metadata) is a much smaller thing than
a shared scheduler and can be added behind the same trait.

## Design (approach A)

### Shape

```
/play, list loader, autoplay, dashboard add, game clip
        │ submit(Job) -> JobHandle
        ▼
   Resolver (one per bot process)
     ├─ waiting: jobs grouped by guild, then by user
     ├─ running: at most `resolve_concurrency` bot-wide
     ├─ records: the last N finished jobs
     └─ Backend (trait)  ── backend 1: in-process chain (today's code)
```

### Job

Typed data, serde-derivable so it can cross a process boundary later:

- `id`
- `guild`, `user` (or autoplay)
- `block`, `place` (the queue entry it fills), both optional
- `query` (what to look up)
- `submitted_at`

### State and record

`Waiting → Running → Done(found | not found | timed out | cancelled)`.

A record keeps the job, `started_at`, `finished_at`, which resolver answered
and the failure reason. Records are held in memory, capped (proposed: 500
bot-wide), and are not saved across a restart.

### Scheduling

- One bot-wide limit, `resolve_concurrency` (the setting added in v0.55.0
  changes meaning from per-list to bot-wide; default stays 4).
- Fair turns: round-robin across guilds, then across users within a guild, so
  one 300-track list cannot starve a single `/play` in another server.
- Priority inside a user's jobs: the place nearest to playing goes first. The
  queue tells the resolver its play order when it changes.
- A single `/play` (one job, nothing else waiting for that user) is never
  behind another user's list by more than one turn.

### Ordering (the open design point)

Today the list loader guarantees a list plays in order by applying results in
list order itself. With results arriving as they land, that guarantee has to
live somewhere else. Proposed: it moves into the queue. A list's block plays
its places in block order and never plays a later place of the same block
while an earlier one is still loading. Then the resolver may fill places in
any order, and a slow first lookup no longer holds up the ones behind it.
This is a change to queue rules (`next_up`) and needs its own tests.

### Control

- `cancel(job)`, `cancel_block(block)`, `cancel_guild(guild)`. Removing a
  place or a block, `/stop` and `/leave` call these. Cancelling a running job
  drops its future.
- `retry(job)` for a not-found or timed-out job whose place still exists.
- The 60-second limit per lookup stays, enforced by the resolver.

### Status

- `snapshot() -> ResolverView`: counts and jobs by state, grouped by guild and
  user, with ages. Typed, for the dashboard and a `/diagnose` line.
- Metrics: waiting and running gauges, wait time and run time histograms.
- The existing per-lookup metrics stay where they are.

### Clients

`/play` single track, the list loader, autoplay, the dashboard add and the
guessing-game clip submit jobs and await their handles. A command still waits
for its own jobs so its reply and a shop charge settle as they do now, but
the jobs no longer belong to the command: if the command's future is dropped
the resolver cancels them explicitly.

### Backend trait

`resolve(&self, query) -> Result<Resolved, ResolveError>` where `Resolved` is
link + metadata, plus an optional in-process `Warm` that only an in-process
backend sets. No Discord context crosses it.

## Non-goals

- A separate service or repo (approach B).
- Using the Lavalink node for lookups (approach C); the trait leaves room.
- Lazy lookups (only what is about to play). The scheduler makes this a
  policy, added later.
- Saving jobs or records across a restart.
- A cache of past lookups.
- New commands. The block-removal command is its own piece; this gives it
  something to cancel.

## Anti-goals

- `/play` of one track getting slower because a list is loading elsewhere.
- A resolver fault taking playback down: the queue plays what is ready.
- A second place that decides play order.

## Not verified

- Every caller of the lookup functions was counted by search, not read:
  `queue_logged.rs` (the main funnel), the Lavalink rescue, autoplay's probe
  and the guessing game. The dashboard add was not traced.
- Whether losing `Warm` would measurably delay a track's start was not
  measured. It only matters for a remote backend.

## Decided by the owner (2026-12-19)

1. Approach A: the scheduler in the bot, the backend behind a trait, the
   Lavalink node left as a later backend.
2. The limit is bot-wide (default 4), with fair turns per guild and per user.
3. "A list plays in order" moves into the queue's rules, so places may fill in
   any order.
