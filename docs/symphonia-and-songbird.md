# symphonia follows songbird

symphonia reads the audio: every container and codec except Opus. Its version is
songbird's to choose, and there is a trap in our own `Cargo.toml` that is easy to
trip while tidying up.

## The two move together

`songbird` and our direct dependency must resolve to one `symphonia-core`. We hand
songbird sources that implement symphonia's `MediaSource`, and with two versions in
the graph those are two unrelated traits, however alike they look. Bumping only our
side fails like this:

```
error[E0053]: method `create` has an incompatible type for trait
```

So dependabot is told to leave symphonia alone (`.github/dependabot.yml`), and a bump
waits for songbird. Only `crack-music`, `crack-core`, `crack-common` and `songbird`
depend on symphonia, and our side of it is a few imports.

**History:** songbird stayed at 0.5.2 on every branch until October 2026, when its
`serenity-next` branch moved to 0.6. Our fork took that in for v0.67.0, and nothing in
this workspace had to change but the version.

🪤 symphonia 0.6.1 seeks WebM by jumping in the stream, even one that only goes forward,
as YouTube's do here. Seeking in a YouTube song failed and ended it. Our songbird fork
reads ahead instead (`Parsed::seek`, `f265e2ed`): keep that until symphonia fixes it.

## 🪤 The trap: do not "clean up" our direct dependency

songbird re-exports symphonia, which suggests an obvious tidy-up: drop our direct
dependency and import `MediaSource` from songbird.

**That would silently break audio playback.** Compare the declarations:

```toml
# ours -- Cargo.toml
symphonia = { version = "0.6", features = ["all-formats", "all-codecs", "opt-simd"] }

# songbird's
symphonia = { default-features = false, optional = true, version = "0.6" }
```

songbird enables **no format or codec features at all**. Ours is what switches on MP3,
AAC, FLAC, Vorbis, MKV and ISO-MP4, through cargo's feature unification. Without it the
bot still compiles and can play almost nothing.
