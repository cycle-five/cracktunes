//! The `/metrics` listener: a Prometheus recorder plus a tiny axum server on its own port.

use crate::labels::{
    CacheOutcome, EndOutcome, FailureReason, GatewayEvent, MatchFate, MatchGrade, MatchVia,
    ProxyOutcome, RequestOutcome, ResolveOutcome, SearchFallbackOutcome, SearchFallbackReason,
    SleevenoteServed, Source, SuggestionLabelOutcome,
};
use crate::names;
use axum::{extract::State, routing::get, Router};
use metrics::{counter, describe_counter, describe_gauge, describe_histogram, gauge, Unit};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use metrics_process::Collector;
use std::net::SocketAddr;
use tokio::net::TcpListener;

pub const BIND_ENV: &str = "METRICS_BIND";
/// The dashboard's listen address; the metrics listener must not take its port.
const WEB_BIND_ENV: &str = "WEB_BIND";
/// How often the exporter drops idle series and drains histogram buffers.
const UPKEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("not a socket address (want host:port, e.g. 0.0.0.0:9091): {0:?}")]
    BadAddress(String),
    #[error("could not bind the metrics listener: {0}")]
    Bind(std::io::Error),
    #[error("the port is the dashboard's ({WEB_BIND_ENV}); pick another {BIND_ENV}")]
    PortClash,
    #[error("a metrics recorder is already installed in this process")]
    AlreadyInstalled,
}

#[derive(Clone)]
struct Scrape {
    handle: PrometheusHandle,
    process: Collector,
}

/// Reads `METRICS_BIND` and starts the listener if it is set. Never panics, never
/// returns an error: a listener that cannot start logs one ERROR line and the bot
/// carries on. Needs a tokio runtime; outside one it logs an ERROR line and returns.
pub fn spawn_if_configured(version: &'static str) {
    let bind = match std::env::var(BIND_ENV) {
        Ok(bind) if !bind.trim().is_empty() => bind,
        _ => {
            tracing::info!("metrics off");
            return;
        },
    };
    if tokio::runtime::Handle::try_current().is_err() {
        tracing::error!("metrics off: {BIND_ENV}={bind}: not inside a tokio runtime");
        return;
    }
    // Parse, bind and install the recorder before returning, so an event fired
    // right after this call is recorded; only the accept loop runs in the background.
    match start(bind.trim(), version) {
        Ok(addr) => tracing::info!("metrics on {addr}"),
        Err(e) => tracing::error!("metrics off: {BIND_ENV}={bind}: {e}"),
    }
}

/// The testable core: the address actually bound, or the reason metrics are off.
/// The address is parsed and bound before the global recorder is installed, so a
/// bad or taken address leaves the process untouched.
pub async fn serve(bind: &str, version: &'static str) -> Result<SocketAddr, ServeError> {
    start(bind, version)
}

/// Synchronous half of start-up; spawns only the accept loop. Needs a tokio runtime.
fn start(bind: &str, version: &'static str) -> Result<SocketAddr, ServeError> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| ServeError::BadAddress(bind.to_owned()))?;
    if let Ok(web) = std::env::var(WEB_BIND_ENV) {
        if same_port(bind, &web) {
            return Err(ServeError::PortClash);
        }
    }
    let std_listener = std::net::TcpListener::bind(addr).map_err(ServeError::Bind)?;
    std_listener
        .set_nonblocking(true)
        .map_err(ServeError::Bind)?;
    let local = std_listener.local_addr().map_err(ServeError::Bind)?;
    let listener = TcpListener::from_std(std_listener).map_err(ServeError::Bind)?;

    let handle = install_recorder()?;
    describe_all();
    gauge!(names::BUILD_INFO, "version" => version).set(1.0);
    for zeroed in [
        names::GATEWAY_CONNECTED,
        names::GATEWAY_LAST_EVENT,
        names::VOICE_CONNECTIONS,
        names::TRACKS_PLAYING,
        names::QUEUED_TRACKS,
        names::RESOLVER_WAITING,
        names::RESOLVER_RUNNING,
    ] {
        gauge!(zeroed).set(0.0);
    }
    zero_counters();
    let process = Collector::default();
    process.describe();

    let upkeep = handle.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(UPKEEP_EVERY);
        loop {
            every.tick().await;
            upkeep.run_upkeep();
        }
    });
    let app = Router::new()
        .route("/metrics", get(scrape))
        .with_state(Scrape { handle, process });
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("metrics listener stopped: {e}");
        }
    });
    Ok(local)
}

/// True when both strings are socket addresses on the same port.
fn same_port(metrics_bind: &str, web_bind: &str) -> bool {
    match (
        metrics_bind.trim().parse::<SocketAddr>(),
        web_bind.trim().parse::<SocketAddr>(),
    ) {
        (Ok(m), Ok(w)) => m.port() == w.port(),
        _ => false,
    }
}

/// Touch every bounded counter series so each is exported at 0 from the start;
/// Prometheus `increase()` cannot see a series that first appears already at 1.
/// Series with a `command` or `guild_id` label are unbounded and not registered.
fn zero_counters() {
    for outcome in ProxyOutcome::ALL {
        counter!(names::PROXY_FALLBACK, "outcome" => outcome.as_str()).increment(0);
    }
    counter!(names::PROXY_FALLBACK_ATTEMPTS).increment(0);
    for event in GatewayEvent::ALL {
        counter!(names::GATEWAY_EVENTS, "event" => event.as_str()).increment(0);
    }
    for source in Source::ALL {
        for reason in FailureReason::ALL {
            counter!(names::TRACK_FAILURES, "source" => source.as_str(), "reason" => reason.as_str())
                .increment(0);
        }
        for outcome in ResolveOutcome::ALL {
            counter!(names::TRACK_RESOLVES, "source" => source.as_str(), "outcome" => outcome.as_str())
                .increment(0);
        }
        counter!(names::TRACKS_STARTED, "source" => source.as_str()).increment(0);
    }
    for reason in SearchFallbackReason::ALL {
        for outcome in SearchFallbackOutcome::ALL {
            counter!(names::SEARCH_FALLBACK, "reason" => reason.as_str(), "outcome" => outcome.as_str())
                .increment(0);
        }
    }
    for outcome in SuggestionLabelOutcome::ALL {
        counter!(names::SUGGESTION_LABEL, "outcome" => outcome.as_str()).increment(0);
    }
    for outcome in RequestOutcome::ALL {
        for served in SleevenoteServed::ALL {
            counter!(
                names::SLEEVENOTE_REQUESTS,
                "outcome" => outcome.as_str(),
                "served_by" => served.as_str()
            )
            .increment(0);
        }
    }
    for outcome in CacheOutcome::ALL {
        counter!(names::MATCH_CACHE, "outcome" => outcome.as_str()).increment(0);
    }
    for via in MatchVia::ALL {
        for grade in MatchGrade::ALL {
            for fate in MatchFate::ALL {
                counter!(
                    names::MATCHED_SONGS,
                    "via" => via.as_str(),
                    "grade" => grade.as_str(),
                    "fate" => fate.as_str()
                )
                .increment(0);
            }
        }
    }
    for outcome in EndOutcome::ALL {
        counter!(names::TRACKS_ENDED, "outcome" => outcome.as_str()).increment(0);
    }
}

async fn scrape(State(s): State<Scrape>) -> String {
    s.process.collect();
    s.handle.render()
}

fn install_recorder() -> Result<PrometheusHandle, ServeError> {
    let histograms: [(&str, &[f64]); 10] = [
        (names::COMMAND_DURATION, &names::COMMAND_BUCKETS),
        (names::TRACK_RESOLVE_DURATION, &names::COMMAND_BUCKETS),
        (names::AUTOCOMPLETE_DURATION, &names::AUTOCOMPLETE_BUCKETS),
        (names::RESOLVER_WAIT, &names::RESOLVER_BUCKETS),
        (names::RESOLVER_RUN, &names::RESOLVER_BUCKETS),
        (
            names::SLEEVENOTE_REQUEST_DURATION,
            &names::SLEEVENOTE_BUCKETS,
        ),
        (names::EXPAND_DURATION, &names::SLEEVENOTE_BUCKETS),
        (names::LOOKUP_STEP_DURATION, &names::COMMAND_BUCKETS),
        (names::FIRST_AUDIO, &names::FIRST_AUDIO_BUCKETS),
        (names::MATCH_SCORE, &names::MATCH_SCORE_BUCKETS),
    ];
    let mut builder = PrometheusBuilder::new();
    for (name, buckets) in histograms {
        builder = builder
            .set_buckets_for_metric(Matcher::Full(name.to_owned()), buckets)
            .map_err(|_| ServeError::AlreadyInstalled)?;
    }
    let recorder = builder.build_recorder();
    let handle = recorder.handle();
    metrics::set_global_recorder(recorder).map_err(|_| ServeError::AlreadyInstalled)?;
    Ok(handle)
}

fn describe_all() {
    describe_gauge!(
        names::BUILD_INFO,
        "Always 1; the version label is the running build."
    );
    describe_gauge!(
        names::GATEWAY_CONNECTED,
        "1 if a gateway event arrived in the last 120 s; re-evaluated every 15 s."
    );
    describe_gauge!(
        names::GATEWAY_LAST_EVENT,
        Unit::Seconds,
        "Unix time of the most recent gateway event received."
    );
    describe_gauge!(
        names::GATEWAY_LATENCY,
        Unit::Seconds,
        "Gateway heartbeat latency."
    );
    describe_counter!(
        names::GATEWAY_EVENTS,
        "Gateway ready/resumed/reconnect events."
    );
    describe_gauge!(names::GUILDS, "Servers the bot is in.");
    describe_gauge!(names::VOICE_CONNECTIONS, "Active voice connections.");
    describe_gauge!(names::TRACKS_PLAYING, "Tracks currently playing.");
    describe_gauge!(names::QUEUED_TRACKS, "Tracks queued across all servers.");
    describe_counter!(names::COMMANDS, "Commands invoked, by name and kind.");
    describe_counter!(names::COMMAND_ERRORS, "Commands that returned an error.");
    describe_histogram!(names::COMMAND_DURATION, Unit::Seconds, "Command run time.");
    describe_histogram!(
        names::AUTOCOMPLETE_DURATION,
        Unit::Seconds,
        "Autocomplete response time."
    );
    describe_counter!(
        names::TRACK_RESOLVES,
        "Track resolutions, by source and outcome."
    );
    describe_histogram!(
        names::TRACK_RESOLVE_DURATION,
        Unit::Seconds,
        "Track resolution time."
    );
    describe_counter!(
        names::TRACK_FAILURES,
        "Track failures, by source and reason."
    );
    describe_counter!(
        names::TRACKS_STARTED,
        "Tracks that started playing, by source."
    );
    describe_counter!(names::TRACKS_ENDED, "Tracks that ended, by outcome.");
    describe_gauge!(
        names::RESOLVER_WAITING,
        "Lookups waiting for a resolver slot."
    );
    describe_gauge!(names::RESOLVER_RUNNING, "Lookups holding a resolver slot.");
    describe_histogram!(
        names::RESOLVER_WAIT,
        Unit::Seconds,
        "Time a lookup waited for a resolver slot."
    );
    describe_histogram!(
        names::RESOLVER_RUN,
        Unit::Seconds,
        "Time a lookup held a resolver slot."
    );
    describe_gauge!(names::GUILD_INFO, "Always 1; maps a guild_id to its name.");
    describe_counter!(names::GUILD_COMMANDS, "Commands invoked per server.");
    describe_counter!(names::GUILD_TRACKS_STARTED, "Tracks started per server.");
    describe_counter!(
        names::GUILD_PLAYBACK_SECONDS,
        Unit::Seconds,
        "Seconds of playback per server."
    );
    describe_counter!(
        names::GUILD_VOICE_CONNECTED_SECONDS,
        Unit::Seconds,
        "Seconds connected to voice per server."
    );
    describe_counter!(
        names::PROXY_FALLBACK,
        "Gated tracks sent through the residential proxy, by outcome."
    );
    describe_counter!(
        names::PROXY_FALLBACK_ATTEMPTS,
        "Residential proxy sessions tried."
    );
    describe_counter!(
        names::SEARCH_FALLBACK,
        "Search fallbacks, by reason and outcome."
    );
    describe_counter!(
        names::SLEEVENOTE_REQUESTS,
        "Requests to sleevenote, by outcome and how it was served."
    );
    describe_histogram!(
        names::SLEEVENOTE_REQUEST_DURATION,
        Unit::Seconds,
        "Sleevenote request time, by how it was served."
    );
    describe_histogram!(
        names::EXPAND_DURATION,
        Unit::Seconds,
        "Time to expand a /play link into a listing, by source and outcome."
    );
    describe_histogram!(
        names::LOOKUP_STEP_DURATION,
        Unit::Seconds,
        "Time of one track lookup step, by step and outcome."
    );
    describe_histogram!(
        names::FIRST_AUDIO,
        Unit::Seconds,
        "Time from a queue playing nothing to its next track becoming playable."
    );
    describe_counter!(
        names::MATCHED_SONGS,
        "Songs matched by a search that ended without failing, by search, grade and fate."
    );
    describe_counter!(
        names::MATCH_CACHE,
        "Songs asked of the match cache, by what it had."
    );
    describe_histogram!(
        names::MATCH_SCORE,
        "How well a search's hit fits the song asked for, from 0 to 1."
    );
    describe_counter!(
        names::SUGGESTION_LABEL,
        "Suggestion labels remembered or stripped."
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Minimal HTTP/1.1 GET: returns (status line, body).
    async fn get(addr: SocketAddr, path: &str) -> (String, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).await.unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.lines().next().unwrap().to_owned(), body.to_owned())
    }

    /// `^[a-zA-Z_:][a-zA-Z0-9_:]*(\{.*\})? [0-9eE+.\-]+$`, without a regex dependency.
    fn is_exposition_line(line: &str) -> bool {
        let Some((series, value)) = line.rsplit_once(' ') else {
            return false;
        };
        let name = match series.split_once('{') {
            Some((name, rest)) => {
                if !rest.ends_with('}') {
                    return false;
                }
                name
            },
            None => series,
        };
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == ':')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
            && !value.is_empty()
            && value
                .chars()
                .all(|c| c.is_ascii_digit() || "eE+.-".contains(c))
    }

    #[tokio::test]
    async fn serves_build_info_and_zeroed_gauges() {
        let addr = serve("127.0.0.1:0", "9.9.9").await.expect("serve");
        crate::set_guild_info(1, "a\"b\\c\nd 🎵");
        let (status, body) = get(addr, "/metrics").await;
        assert!(status.contains("200"), "{status}");
        for want in [
            "cracktunes_build_info{version=\"9.9.9\"} 1",
            "cracktunes_gateway_connected 0",
            "cracktunes_voice_connections 0",
            "cracktunes_tracks_playing 0",
            "cracktunes_queued_tracks 0",
            "cracktunes_resolver_waiting 0",
            "cracktunes_resolver_running 0",
            "cracktunes_gateway_last_event_timestamp_seconds 0",
            "cracktunes_proxy_fallback_total{outcome=\"recovered\"} 0",
            "cracktunes_proxy_fallback_total{outcome=\"exhausted\"} 0",
            "cracktunes_proxy_fallback_total{outcome=\"error\"} 0",
            "cracktunes_gateway_events_total{event=\"reconnect\"} 0",
            "cracktunes_tracks_ended_total{outcome=\"skipped\"} 0",
            "name=\"a\\\"b\\\\c\\nd 🎵\"",
        ] {
            assert!(body.contains(want), "missing {want:?} in:\n{body}");
        }
        assert!(
            body.lines()
                .any(|l| l.starts_with("cracktunes_guild_info{") && l.contains("guild_id=\"1\"")),
            "no guild_info line in:\n{body}"
        );
        for line in body
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            assert!(is_exposition_line(line), "malformed line {line:?}");
        }
        let (status, _) = get(addr, "/other").await;
        assert!(status.contains("404"), "{status}");
    }

    #[test]
    fn the_dashboard_port_is_recognised() {
        assert!(same_port("0.0.0.0:8090", "127.0.0.1:8090"));
        assert!(same_port(" 0.0.0.0:8090 ", "0.0.0.0:8090"));
        assert!(!same_port("0.0.0.0:9091", "0.0.0.0:8090"));
        assert!(!same_port("0.0.0.0:9091", "not an address"));
        assert!(!same_port("nope", "0.0.0.0:8090"));
    }

    #[test]
    fn every_counter_family_is_zeroed_from_the_label_enums() {
        let ((), c) = crate::testing::capture(zero_counters);
        let n = |name: &str| c.series().iter().filter(|(k, _)| k == name).count();
        assert_eq!(n(names::PROXY_FALLBACK), 3);
        assert_eq!(n(names::PROXY_FALLBACK_ATTEMPTS), 1);
        assert_eq!(n(names::GATEWAY_EVENTS), 3);
        assert_eq!(n(names::TRACK_FAILURES), 5 * 6);
        assert_eq!(n(names::TRACK_RESOLVES), 5 * 2);
        assert_eq!(n(names::TRACKS_STARTED), 5);
        assert_eq!(n(names::SEARCH_FALLBACK), 2 * 3);
        assert_eq!(n(names::SUGGESTION_LABEL), 2);
        assert_eq!(n(names::SLEEVENOTE_REQUESTS), 2 * 7);
        assert_eq!(n(names::TRACKS_ENDED), 3);
        for (name, labels) in c.series() {
            assert!(
                labels
                    .iter()
                    .all(|(k, _)| k != "command" && k != "guild_id"),
                "{name} pre-registers an unbounded label"
            );
        }
    }

    #[test]
    fn the_dashboards_port_is_refused() {
        // `start` reads WEB_BIND from the environment; the clash is checked before binding.
        std::env::set_var(WEB_BIND_ENV, "0.0.0.0:8090");
        let r = start("127.0.0.1:8090", "x");
        std::env::remove_var(WEB_BIND_ENV);
        assert!(matches!(r, Err(ServeError::PortClash)), "{r:?}");
    }

    #[test]
    fn spawn_outside_a_runtime_returns_without_panicking() {
        std::env::set_var(BIND_ENV, "127.0.0.1:0");
        spawn_if_configured("x");
        std::env::remove_var(BIND_ENV);
    }

    #[tokio::test]
    async fn a_bad_address_is_an_error_not_a_panic() {
        for b in ["9091", "localhost:9091", "", "0.0.0.0:99999"] {
            assert!(
                matches!(serve(b, "x").await, Err(ServeError::BadAddress(_))),
                "{b:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_taken_port_is_an_error_not_a_panic() {
        let held = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taken = held.local_addr().unwrap().to_string();
        assert!(matches!(serve(&taken, "x").await, Err(ServeError::Bind(_))));
    }
}
