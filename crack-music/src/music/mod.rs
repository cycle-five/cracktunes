pub mod audit;
pub mod audit_view;
pub mod autoplay;
#[cfg(test)]
mod autoplay_probe;
pub mod connected;
pub mod disconnect;
pub mod door;
pub mod guild_queue;
pub mod held;
pub mod homecoming;
pub mod keeper;
pub mod lavalink;
pub mod lease;
pub mod lookup;
pub mod mine;
pub mod moves;
pub mod ops;
pub mod pace;
pub mod perms;
pub mod pick_up;
pub mod play_order;
pub mod player;
pub mod playing;
pub mod policy;
pub mod query;
pub mod resolver;
pub(crate) use query::NewQueryType;
pub mod queue;
pub mod remote;
pub mod search;
pub mod shelf;
pub mod songbird_player;
pub mod surface;
pub mod turn;
pub mod view;
pub mod voice;

pub use lease::{PlaybackOwner, QueueGuard};

/// The music player's state, without `Data`: the pool, songbird, the lease
/// maps and the rest the player reads. `Data::music_data` builds one; the maps
/// are shared with `Data`, not copied.
#[derive(Clone)]
pub struct MusicData {
    pub database_pool: Option<sqlx::PgPool>,
    /// The voice connections: the one owner of songbird's manager and calls.
    pub voices: voice::Voices,
    pub ct_client: crack_testing::CrackTrackClient<'static>,
    /// The bot-wide lookup line: every `/play` lookup goes through it.
    pub resolver: std::sync::Arc<resolver::Resolver>,
    pub http_client: reqwest::Client,
    pub audit_tx: Option<tokio::sync::mpsc::Sender<audit::AuditEvent>>,
    pub play_log_writer: Option<tokio::sync::mpsc::Sender<crate::db::MetadataMsg>>,
    pub autoplay_buffer: std::sync::Arc<autoplay::AutoplayBuffer>,
    pub guild_cache_map: std::sync::Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<serenity::all::GuildId, crack_guild::cache::GuildCache>,
        >,
    >,
    pub playback_owners:
        std::sync::Arc<dashmap::DashMap<serenity::all::GuildId, lease::PlaybackOwner>>,
    pub queue_locks: std::sync::Arc<
        dashmap::DashMap<serenity::all::GuildId, std::sync::Arc<tokio::sync::Mutex<()>>>,
    >,
    pub guild: crack_guild::operations::GuildData,
    pub surface: std::sync::Arc<dyn surface::Surface>,
    /// Every guild's own queue.
    pub queues: guild_queue::Queues,
    /// Every person's queues.
    pub slots: shelf::Slots,
    /// The values the rules for those queues go by.
    pub rules: policy::Rules,
}

impl std::fmt::Debug for MusicData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MusicData")
            .field("database_pool", &self.database_pool)
            .field("guild", &self.guild)
            .finish_non_exhaustive()
    }
}
