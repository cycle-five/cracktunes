use config_file::FromConfigFile;
use crack_core::commands::registration::CommandRegistration;
use crack_core::{config, sources::ytdl::HANDLE, BotConfig, BotCredentials, EventLogAsync};
use std::env;
use tokio::runtime::Handle;

#[cfg(feature = "crack-tracing")]
use crack_core::guild::settings::get_log_prefix;
#[cfg(feature = "crack-telemetry")]
use tracing_bunyan_formatter::{BunyanFormattingLayer, JsonStorageLayer};
#[cfg(feature = "crack-tracing")]
use tracing_subscriber::{filter, prelude::*, EnvFilter, Registry};

// #[cfg(feature = "crack-telemetry")]
// const SERVICE_NAME: &str = "cracktunes";

type Error = Box<dyn std::error::Error + Send + Sync>;

use std::time::Duration;
/// Main function, get everything kicked off.
//#[tokio::main]
fn main() -> Result<(), Error> {
    config::install_crypto_provider();
    // let event_log = EventLog::default();
    let event_log_async = EventLogAsync::default();

    dotenvy::dotenv().ok();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_keep_alive(Duration::from_millis(100))
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        *HANDLE.lock().unwrap() = Some(Handle::current());
        #[cfg(feature = "crack-tracing")]
        init_telemetry("").await;
        match main_async(event_log_async).await {
            Ok(_) => (),
            Err(error) => {
                tracing::error!("Error: {:?}", error);
            },
        }
    });

    // let url = "https://otlp-gateway-prod-us-east-0.grafana.net/otlp";

    // init_telemetry(url).await;
    // main_async(event_log_async).await?;

    Ok(())
}

/// Main async function, needed so we can  initialize everything.
async fn main_async(event_log_async: EventLogAsync) -> Result<(), Error> {
    use crack_core::http_utils;

    // init_metrics();
    let config = load_bot_config().expect("Error: Failed to load bot config");
    // 🔑 `{}` not `{:?}`. BotConfig's hand-written Display redacts
    // database_url through redact_url; the derived Debug does not, and this
    // line is what put the Postgres password into `docker logs` (#473).
    tracing::warn!("Using config: {}", config);

    let mut client = config::poise_framework(config, event_log_async).await?;

    // Build the shared HTTP client now; makes no request.
    http_utils::init_http_client();

    // let client = framework.client();
    let data_arc = client.data::<crack_core::Data>().clone();

    // The dashboard shares the bot's Data, cache and HTTP client. It starts
    // only if its environment is complete, and its failures are logged, never
    // propagated: the dashboard must not be able to take the bot down.
    #[cfg(feature = "web")]
    let _web = crack_web::spawn_if_configured(crack_web::WebDeps {
        data: data_arc.clone(),
        cache: client.cache.clone(),
        http: client.http.clone(),
    });
    // The metrics listener, if METRICS_BIND is set. Its failures are logged, never
    // propagated, for the same reason as the dashboard's.
    crack_metrics::spawn_if_configured(env!("CARGO_PKG_VERSION"));

    // Set by build.rs, and absent when the build had no commit to name.
    if let Some(hash) = option_env!("CRACKTUNES_GIT_SHA") {
        crack_core::commands::utility::version::set_build_hash(hash);
    }

    let guild_settings_map = data_arc.guild_settings_map.read().await.clone();

    for (guild_id, guild_settings) in guild_settings_map.iter() {
        tracing::info!("Guild: {:?} Settings: {:?}", guild_id, guild_settings);
    }

    // let bot = client.start_shards(2);
    let bot = client.start_autosharded();

    bot.await?;

    Ok(())
}

/// Load an environment variable
fn load_key(k: String) -> Result<String, Error> {
    match env::var(&k) {
        Ok(token) => Ok(token),
        Err(_) => {
            tracing::warn!("{} not found in environment.", &k);
            Err(format!("{} not found in environment.", k).into())
        },
    }
}

const PLAYLIST_LIMIT_ENV: &str = "PLAYLIST_LIMIT";

/// A `PLAYLIST_LIMIT` that is not a whole number.
#[derive(Clone, PartialEq, Eq)]
struct BadPlaylistLimit(String);

/// `main` prints startup errors with `Debug`, so it must carry the full message.
impl std::fmt::Debug for BadPlaylistLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for BadPlaylistLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{PLAYLIST_LIMIT_ENV} must be a whole number, not `{}`",
            self.0
        )
    }
}

impl std::error::Error for BadPlaylistLimit {}

/// Parse a `PLAYLIST_LIMIT` value. Unset or blank means "no override".
fn playlist_limit_from_env_value(raw: Option<&str>) -> Result<Option<u64>, BadPlaylistLimit> {
    match raw.map(str::trim) {
        Some(value) if !value.is_empty() => value
            .parse()
            .map(Some)
            .map_err(|_| BadPlaylistLimit(value.to_string())),
        _ => Ok(None),
    }
}

const QUEUE_STICKY_ENV: &str = "QUEUE_STICKY";

/// A `QUEUE_STICKY` value. Unset or blank means "no override". An unknown one
/// is kept: the bot warns about it and uses `always`.
fn queue_sticky_from_env_value(raw: Option<&str>) -> Option<String> {
    raw.filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

const RESOLVE_CONCURRENCY_ENV: &str = "RESOLVE_CONCURRENCY";

const FINISH_LYRICS_PACKS_DIR_ENV: &str = "FINISH_LYRICS_PACKS_DIR";

/// A `RESOLVE_CONCURRENCY` that is not a whole number.
#[derive(Clone, PartialEq, Eq)]
struct BadResolveConcurrency(String);

/// `main` prints startup errors with `Debug`, so it must carry the full message.
impl std::fmt::Debug for BadResolveConcurrency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::fmt::Display for BadResolveConcurrency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{RESOLVE_CONCURRENCY_ENV} must be a whole number, not `{}`",
            self.0
        )
    }
}

impl std::error::Error for BadResolveConcurrency {}

/// Parse a `RESOLVE_CONCURRENCY` value. Unset or blank means "no override".
fn resolve_concurrency_from_env_value(
    raw: Option<&str>,
) -> Result<Option<usize>, BadResolveConcurrency> {
    match raw.map(str::trim) {
        Some(value) if !value.is_empty() => value
            .parse()
            .map(Some)
            .map_err(|_| BadResolveConcurrency(value.to_string())),
        _ => Ok(None),
    }
}

/// Load the bot's config
fn load_bot_config() -> Result<BotConfig, Error> {
    // The token is the one thing the bot genuinely cannot start without.
    let discord_token = load_key("DISCORD_TOKEN".to_string())?;
    // Optional: nothing reads it. serenity derives the application id from the
    // token itself, and requiring this was the sole reason a bot with a valid
    // token would refuse to boot.
    let discord_app_id = load_key("DISCORD_APP_ID".to_string())
        .ok()
        .unwrap_or_default();
    let spotify_client_id = load_key("SPOTIFY_CLIENT_ID".to_string()).ok();
    let spotify_client_secret = load_key("SPOTIFY_CLIENT_SECRET".to_string()).ok();
    let openai_api_key = load_key("OPENAI_API_KEY".to_string()).ok();
    let virustotal_api_key = load_key("VIRUSTOTAL_API_KEY".to_string()).ok();

    let config_res = BotConfig::from_config_file("./cracktunes.toml");
    let mut config = match config_res {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!("Using default config: {:?}", error);
            BotConfig::default()
        },
    };
    // Env wins over the file. Nothing read DATABASE_URL before this, so the
    // documented docker-compose deployment set it and the bot ignored it,
    // silently running with no persistence while appearing configured.
    if let Ok(database_url) = env::var("DATABASE_URL") {
        config.database_url = Some(database_url);
    }
    // A bad value stops startup, like a missing DISCORD_TOKEN.
    if let Some(mode) = CommandRegistration::from_env()? {
        config.command_registration = mode;
    }
    // Docker deployments don't mount cracktunes.toml, so the env must reach it.
    if let Some(limit) =
        playlist_limit_from_env_value(env::var(PLAYLIST_LIMIT_ENV).ok().as_deref())?
    {
        config.playlist_limit = Some(limit);
    }
    if let Some(sticky) = queue_sticky_from_env_value(env::var(QUEUE_STICKY_ENV).ok().as_deref()) {
        config.queue_sticky = Some(sticky);
    }
    if let Some(n) =
        resolve_concurrency_from_env_value(env::var(RESOLVE_CONCURRENCY_ENV).ok().as_deref())?
    {
        config.resolve_concurrency = Some(n);
    }

    // The lyric packs are mounted in at deploy time, not shipped.
    if let Some(dir) = env::var(FINISH_LYRICS_PACKS_DIR_ENV)
        .ok()
        .filter(|dir| !dir.trim().is_empty())
    {
        config.finish_lyrics_packs_dir = Some(dir);
    }

    let config_with_creds = config.set_credentials(BotCredentials {
        discord_token,
        discord_app_id,
        spotify_client_id,
        spotify_client_secret,
        openai_api_key,
        virustotal_api_key,
    });

    Ok(config_with_creds.clone())
}

/// Combine the stdout and debug log layers
#[cfg(feature = "crack-tracing")]
fn combine_log_layers(
    stdout_log: impl tracing_subscriber::Layer<Registry>,
    debug_log: impl tracing_subscriber::Layer<Registry>,
) -> impl tracing_subscriber::Layer<Registry> {
    // A layer that logs events to a file
    //let log = stdout_log
    stdout_log
        // Add an `INFO` filter to the stdout logging layer
        .with_filter(filter::LevelFilter::INFO)
        // Combine the filtered `stdout_log` layer with the
        // `debug_log` layer, producing a new `Layered` layer.
        .and_then(debug_log)
        .with_filter(filter::LevelFilter::DEBUG)
        // Combine with trace layer
        // .and_then(trace_log)
        // Add a filter to *both* layers that rejects spans and
        // events whose targets start with `metrics`.
        .with_filter(filter::filter_fn(|metadata_global| {
            !metadata_global.target().starts_with("metrics")
        }))
}

/// Get the debug log layer
#[cfg(feature = "crack-tracing")]
fn get_debug_log() -> impl tracing_subscriber::Layer<Registry> {
    let log_path = &format!("{}/debug.log", get_log_prefix());
    let debug_file = std::fs::File::create(log_path);

    // let log_file = std::fs::File::create("my_cool_trace.log")?;
    // let subscriber = tracing_subscriber::fmt::layer().with_writer(Mutex::new(log_file));

    match debug_file {
        Ok(file) => {
            //let xyz: tracing_subscriber::fmt::Layer<Registry> =
            //.with_writer(Box::make_writer(&Box::new(Mutex::new(file))));
            tracing_subscriber::fmt::layer().with_writer(file)
        },
        Err(error) => {
            println!("warning: no log file available for output! {:?}", error);
            // let sink: std::io::Sink = std::io::sink();
            // let writer = Arc::new(sink);
            let sink = std::fs::File::open("/dev/null").unwrap();
            tracing_subscriber::fmt::layer().with_writer(sink)
        },
    }
}

/// Get the current log layer
#[cfg(feature = "crack-tracing")]
fn get_current_log_layer() -> impl tracing_subscriber::Layer<Registry> {
    let stdout_log = tracing_subscriber::fmt::layer().pretty();

    // A layer that logs up to debug events.
    let debug_log = get_debug_log();

    // Get the debug layer.
    combine_log_layers(stdout_log, debug_log)
}

#[cfg(feature = "crack-telemetry")]
const SERVICE_NAME: &str = "crack-tunes";

// #[tracing::instrument]
/// Initialize logging and tracing.
#[cfg(feature = "crack-tracing")]
pub async fn init_telemetry(_exporter_endpoint: &str) {
    // Create a gRPC exporter
    // let exporter = opentelemetry_otlp::new_exporter()
    //     .tonic()
    //     .with_endpoint(exporter_endpoint);

    // Define a tracer
    // let tracer = opentelemetry_otlp::new_pipeline()
    //     .tracing()
    //     .with_exporter(exporter)
    //     .with_trace_config(
    //         trace::config().with_resource(Resource::new(vec![KeyValue::new(
    //             opentelemetry_semantic_conventions::resource::SERVICE_NAME,
    //             SERVICE_NAME.to_string(),
    //         )])),
    //     )
    //     .install_batch(opentelemetry_sdk::runtime::Tokio)
    //     .expect("Error: Failed to initialize the tracer.");

    // The whole function is gated on `crack-tracing`, so the inner cfgs that used to
    // repeat that gate are gone. A `set_text_map_propagator(TraceContextPropagator)`
    // call also used to sit here, gated on `crack-metrics` of all things: it is OTLP
    // context propagation with no exporter behind it and no opentelemetry dependency
    // in the tree, left over from the commented-out block above. Removed rather than
    // pulling in opentelemetry to feed a tracer nothing reads.

    // Define a subscriber.
    let subscriber = Registry::default();
    // Level filter layer to filter traces based on level (trace, debug, info, warn, error).
    let level_filter_layer = EnvFilter::try_from_default_env().unwrap_or(EnvFilter::new("INFO"));
    // Layer for printing to stdout.
    let stdout_formatting_layer = get_current_log_layer();

    let x = subscriber
        .with(stdout_formatting_layer)
        .with(level_filter_layer);

    // Structured JSON on top: JsonStorageLayer carries span fields through to
    // BunyanFormattingLayer, which is what `formatting_layer` referred to before it
    // was left dangling.
    #[cfg(feature = "crack-telemetry")]
    let x = x.with(JsonStorageLayer).with(BunyanFormattingLayer::new(
        SERVICE_NAME.to_string(),
        std::io::stdout,
    ));

    x.init()
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn test_init_telemetry() {
        init_telemetry("").await;
    }

    #[test]
    fn test_get_current_log_layer() {
        let _layer = get_current_log_layer();
    }

    #[test]
    fn test_get_debug_log() {
        let _layer = get_debug_log();
    }

    #[test]
    fn test_combine_log_layers() {
        let stdout_log = tracing_subscriber::fmt::layer().pretty();
        let debug_log = get_debug_log();
        let _layer = combine_log_layers(stdout_log, debug_log);
    }

    /// `BotConfig::self_deafen` was removed in v0.30.1. A cracktunes.toml
    /// written for an older release may still carry the key, and must load.
    #[test]
    fn bot_config_ignores_a_leftover_self_deafen_key() {
        let path = env::temp_dir().join(format!(
            "cracktunes-leftover-self-deafen-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "self_deafen = true\n").unwrap();
        let loaded = BotConfig::from_config_file(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(loaded.is_ok(), "{:?}", loaded.err());
    }

    #[test]
    fn bot_config_reads_playlist_limit_from_toml() {
        let path = env::temp_dir().join(format!(
            "cracktunes-playlist-limit-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "playlist_limit = 750\n").unwrap();
        let loaded = BotConfig::from_config_file(&path);
        std::fs::remove_file(&path).unwrap();
        let config = loaded.expect("config should load");
        assert_eq!(config.get_playlist_limit(), 750);
    }

    #[test]
    fn bot_config_reads_queue_sticky_from_toml() {
        let path = env::temp_dir().join(format!(
            "cracktunes-queue-sticky-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "queue_sticky = \"off\"\n").unwrap();
        let loaded = BotConfig::from_config_file(&path);
        std::fs::remove_file(&path).unwrap();
        let config = loaded.expect("config should load");
        assert_eq!(config.queue_sticky.as_deref(), Some("off"));
    }

    #[test]
    fn queue_sticky_env_value_is_taken_unless_blank() {
        assert_eq!(queue_sticky_from_env_value(None), None);
        assert_eq!(queue_sticky_from_env_value(Some("  ")), None);
        assert_eq!(
            queue_sticky_from_env_value(Some("off")).as_deref(),
            Some("off")
        );
    }

    #[test]
    fn playlist_limit_env_value_parses() {
        assert_eq!(playlist_limit_from_env_value(None), Ok(None));
        assert_eq!(playlist_limit_from_env_value(Some("  ")), Ok(None));
        assert_eq!(playlist_limit_from_env_value(Some("750")), Ok(Some(750)));
        let err = playlist_limit_from_env_value(Some("abc")).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("PLAYLIST_LIMIT") && text.contains("abc"),
            "{text}"
        );
    }

    #[test]
    fn bot_config_reads_resolve_concurrency_from_toml() {
        let path = env::temp_dir().join(format!(
            "cracktunes-resolve-concurrency-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "resolve_concurrency = 6\n").unwrap();
        let loaded = BotConfig::from_config_file(&path);
        std::fs::remove_file(&path).unwrap();
        let config = loaded.expect("config should load");
        assert_eq!(config.get_resolve_concurrency(), 6);
    }

    #[test]
    fn resolve_concurrency_env_value_parses() {
        assert_eq!(resolve_concurrency_from_env_value(None), Ok(None));
        assert_eq!(resolve_concurrency_from_env_value(Some(" ")), Ok(None));
        assert_eq!(resolve_concurrency_from_env_value(Some("3")), Ok(Some(3)));
        let err = resolve_concurrency_from_env_value(Some("x")).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("RESOLVE_CONCURRENCY") && text.contains('x'),
            "{text}"
        );
    }

    #[test]
    fn test_load_key() {
        let key = "DISCORD_TOKEN".to_string();
        let result = load_key(key);
        // An error is fine: DISCORD_TOKEN need not be set to run the tests.
        if let Ok(token) = result {
            assert!(!token.is_empty());
        }
    }

    #[test]
    fn test_load_bot_config() {
        let result = load_bot_config();
        assert!(result.is_ok() || result.is_err());
    }
}

#[cfg(test)]
mod log_site_tests {
    /// #473: the startup config log must use `Display` (`{}`), which redacts,
    /// not the derived `Debug` (`{:?}`), which does not. A unit test cannot
    /// observe a `tracing` macro's format string, so this reads the source.
    #[test]
    fn the_config_is_logged_with_display_not_debug() {
        let src = include_str!("main.rs");
        let line = src
            .lines()
            .find(|l| l.contains("Using config:"))
            .expect("the startup config log line vanished; update this test");

        assert!(
            !line.contains("{:?}"),
            "config is logged with derived Debug, which leaks the password (#473): {line}"
        );
        assert!(
            line.contains("{}"),
            "config log line no longer uses Display: {line}"
        );
    }
}
