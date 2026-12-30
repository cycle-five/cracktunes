//! Closed sets of label values. A label is an enum, never a free string, so a
//! title, URL or error text cannot become a time series.

macro_rules! label_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name { $($variant),+ }

        impl $name {
            /// Every variant, for pre-registering series.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
    };
}

label_enum!(Source { Youtube => "youtube", Soundcloud => "soundcloud", Spotify => "spotify", File => "file", Other => "other" });
label_enum!(ResolveOutcome { Ok => "ok", Error => "error" });
label_enum!(FailureReason {
    NoResults => "no_results", Gated => "gated", Drm => "drm",
    Unavailable => "unavailable", Timeout => "timeout", Other => "other"
});
label_enum!(EndOutcome { Finished => "finished", Skipped => "skipped", Errored => "errored" });
label_enum!(CommandKind { Slash => "slash", Prefix => "prefix" });
label_enum!(GatewayEvent { Ready => "ready", Resumed => "resumed", Reconnect => "reconnect" });
label_enum!(ProxyOutcome { Recovered => "recovered", Exhausted => "exhausted", Error => "error" });
label_enum!(SearchFallbackReason { Empty => "empty", Error => "error" });
label_enum!(SearchFallbackOutcome { Found => "found", Empty => "empty", Error => "error" });
label_enum!(RequestOutcome { Ok => "ok", Error => "error" });
label_enum!(SuggestionLabelOutcome { Remembered => "remembered", Stripped => "stripped" });
label_enum!(
    /// How sleevenote served a request: from its cache, or produced on a miss
    /// by which path. `Unknown` for a failed request or an older service that
    /// sent no header.
    SleevenoteServed {
        Fresh => "fresh", Stale => "stale", Negative => "negative",
        Api => "api", Direct => "direct", Browser => "browser", Unknown => "unknown"
    }
);
label_enum!(
    /// What a `/play` link was expanded from before any track was looked up.
    ExpandSource {
        Spotify => "spotify", Lyra => "lyra", YoutubePlaylist => "youtube_playlist",
        OtherUrl => "other_url"
    }
);
label_enum!(
    /// One step of a track lookup: a search for a song known by name, a video
    /// link's details from YouTube's own API, the same from yt-dlp, or the
    /// Lavalink node.
    LookupStep { Search => "search", Info => "info", Ytdlp => "ytdlp", Node => "node" }
);
label_enum!(
    /// What matched a song known by name to a video: a search, or the match an
    /// earlier search left in the cache.
    MatchVia { Rusty => "rusty", Ytdlp => "ytdlp", Lavalink => "lavalink", Cache => "cache" }
);
label_enum!(
    /// How sure a match is. `Strong` and `Fair`: the hit's names and length
    /// were recognised. `Guess`: they were not, but it came first and has the
    /// right length. `Words`: nothing to compare it with but what was typed.
    MatchGrade { Strong => "strong", Fair => "fair", Guess => "guess", Words => "words" }
);
label_enum!(
    /// What the match cache had for a song. `Stale`: a match old enough to be
    /// searched for again.
    CacheOutcome { Hit => "hit", Miss => "miss", Stale => "stale" }
);
label_enum!(
    /// What became of a song that was matched by a search, a sign of whether
    /// the match was right. `QuickSkip`: whoever asked for it skipped it within
    /// seconds of it starting.
    MatchFate { Kept => "kept", QuickSkip => "quick_skip" }
);
label_enum!(
    /// What a lookup waiting for a slot is for: a track asked for by hand, a
    /// listed song that plays soon, or the rest of a list.
    LookupKind { Single => "single", List => "list", Fill => "fill" }
);
label_enum!(
    /// How a lookup step ended. `CutOff`: it was dropped before it returned,
    /// because the lookup hit its time limit, was cancelled or panicked.
    StepOutcome { Ok => "ok", Error => "error", CutOff => "cut_off" }
);
label_enum!(
    /// Where a first-audio time is measured from: the place being taken in the
    /// queue, or (for a track queued already resolved) the queue asking the
    /// player to play it.
    FirstAudioSince { Reserve => "reserve", Play => "play" }
);

impl Source {
    /// The source a URL host belongs to. `None` (a keyword search) is YouTube.
    pub fn from_host(host: Option<&str>) -> Self {
        let Some(host) = host else {
            return Self::Youtube;
        };
        let host = host.to_ascii_lowercase();
        let is = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
        if is("youtube.com") || host == "youtu.be" {
            Self::Youtube
        } else if is("soundcloud.com") {
            Self::Soundcloud
        } else if matches!(
            host.as_str(),
            "open.spotify.com" | "play.spotify.com" | "spotify.link"
        ) {
            Self::Spotify
        } else if host == "cdn.discordapp.com" {
            Self::File
        } else {
            Self::Other
        }
    }
}

impl MatchGrade {
    /// From this score on a match has the right names and nearly the right
    /// length, and is no other version.
    const STRONG: f32 = 0.85;

    /// The grade of a match by its score; `None`: it was not recognised, only
    /// guessed.
    #[must_use]
    pub fn of(score: Option<f32>) -> Self {
        match score {
            Some(score) if score >= Self::STRONG => Self::Strong,
            Some(_) => Self::Fair,
            None => Self::Guess,
        }
    }
}

impl FailureReason {
    /// Bucket an error message. Case-insensitive substring match, first hit wins.
    pub fn classify(error_text: &str) -> Self {
        let text = error_text.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
        if has(&["no results"]) {
            Self::NoResults
        } else if has(&["sign in to confirm", "confirm your age", "login required"]) {
            Self::Gated
        } else if has(&["drm"]) {
            Self::Drm
        } else if has(&["unavailable", "private video", "removed"]) {
            Self::Unavailable
        } else if has(&["timed out", "timeout"]) {
            Self::Timeout
        } else {
            Self::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower_snake(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    }

    #[test]
    fn every_label_value_is_lower_snake_ascii() {
        let all: Vec<&str> = [
            Source::Youtube,
            Source::Soundcloud,
            Source::Spotify,
            Source::File,
            Source::Other,
        ]
        .map(Source::as_str)
        .into_iter()
        .chain([ResolveOutcome::Ok, ResolveOutcome::Error].map(ResolveOutcome::as_str))
        .chain(
            [
                FailureReason::NoResults,
                FailureReason::Gated,
                FailureReason::Drm,
                FailureReason::Unavailable,
                FailureReason::Timeout,
                FailureReason::Other,
            ]
            .map(FailureReason::as_str),
        )
        .chain(
            [
                EndOutcome::Finished,
                EndOutcome::Skipped,
                EndOutcome::Errored,
            ]
            .map(EndOutcome::as_str),
        )
        .chain([CommandKind::Slash, CommandKind::Prefix].map(CommandKind::as_str))
        .chain(
            [
                GatewayEvent::Ready,
                GatewayEvent::Resumed,
                GatewayEvent::Reconnect,
            ]
            .map(GatewayEvent::as_str),
        )
        .chain(
            [
                ProxyOutcome::Recovered,
                ProxyOutcome::Exhausted,
                ProxyOutcome::Error,
            ]
            .map(ProxyOutcome::as_str),
        )
        .chain(
            [SearchFallbackReason::Empty, SearchFallbackReason::Error]
                .map(SearchFallbackReason::as_str),
        )
        .chain(
            [
                SearchFallbackOutcome::Found,
                SearchFallbackOutcome::Empty,
                SearchFallbackOutcome::Error,
            ]
            .map(SearchFallbackOutcome::as_str),
        )
        .chain([RequestOutcome::Ok, RequestOutcome::Error].map(RequestOutcome::as_str))
        .chain(
            [
                SuggestionLabelOutcome::Remembered,
                SuggestionLabelOutcome::Stripped,
            ]
            .map(SuggestionLabelOutcome::as_str),
        )
        .chain(SleevenoteServed::ALL.iter().map(|v| v.as_str()))
        .chain(ExpandSource::ALL.iter().map(|v| v.as_str()))
        .chain(LookupStep::ALL.iter().map(|v| v.as_str()))
        .chain(StepOutcome::ALL.iter().map(|v| v.as_str()))
        .chain(FirstAudioSince::ALL.iter().map(|v| v.as_str()))
        .chain(MatchVia::ALL.iter().map(|v| v.as_str()))
        .chain(MatchFate::ALL.iter().map(|v| v.as_str()))
        .chain(MatchGrade::ALL.iter().map(|v| v.as_str()))
        .chain(CacheOutcome::ALL.iter().map(|v| v.as_str()))
        .chain(LookupKind::ALL.iter().map(|v| v.as_str()))
        .collect();
        assert_eq!(
            all.len(),
            5 + 2 + 6 + 3 + 2 + 3 + 3 + 2 + 3 + 2 + 2 + 7 + 4 + 4 + 3 + 2 + 4 + 2 + 4 + 3 + 3
        );
        for v in all {
            assert!(lower_snake(v), "{v:?} is not lower snake ascii");
        }
    }

    #[test]
    fn source_from_host() {
        let cases = [
            ("www.youtube.com", Source::Youtube),
            ("youtu.be", Source::Youtube),
            ("music.youtube.com", Source::Youtube),
            ("soundcloud.com", Source::Soundcloud),
            ("on.soundcloud.com", Source::Soundcloud),
            ("open.spotify.com", Source::Spotify),
            ("spotify.link", Source::Spotify),
            ("cdn.discordapp.com", Source::File),
            ("bandcamp.com", Source::Other),
        ];
        for (host, want) in cases {
            assert_eq!(Source::from_host(Some(host)), want, "{host}");
        }
        assert_eq!(Source::from_host(None), Source::Youtube);
    }

    #[test]
    fn classify_known_failures() {
        let cases = [
            (
                "no results found for 'ytsearch1:Tyler Cassidy - Chris Watts (02:53)'",
                FailureReason::NoResults,
            ),
            (
                "ERROR: [soundcloud] 2406802521: This video is DRM protected",
                FailureReason::Drm,
            ),
            ("Sign in to confirm you're not a bot", FailureReason::Gated),
            ("Video unavailable", FailureReason::Unavailable),
            ("operation timed out", FailureReason::Timeout),
        ];
        for (text, want) in cases {
            assert_eq!(FailureReason::classify(text), want, "{text}");
        }
    }

    #[test]
    fn classify_unknown_is_other() {
        assert_eq!(FailureReason::classify("xyzzy 7f3a"), FailureReason::Other);
    }
}
