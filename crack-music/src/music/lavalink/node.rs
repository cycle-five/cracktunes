//! One Lavalink v4 node: its REST calls and its websocket.
//!
//! [`NodeApi`] is everything the player asks of a node, so that the player's
//! tests run against a fake. [`Node`] is the real one: REST through reqwest,
//! the websocket through tokio-tungstenite, reconnecting with a back-off and
//! resuming its session so a blip does not stop what is playing.
//!
//! 🔒 The node's password is a secret: it lives in a [`NodePassword`], goes
//! only into the `Authorization` header (marked sensitive), and nothing here
//! prints a request.

use super::model::{Event, Incoming, LoadResult, PlayerInfo, PlayerState, PlayerUpdate};
use dashmap::DashMap;
use futures::StreamExt;
use serde::Serialize;
use serenity::{
    all::{GuildId, UserId},
    async_trait,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    http::{HeaderName, HeaderValue},
    Message,
};

/// How long the node keeps our players playing while the websocket is down.
const RESUME_TIMEOUT_SECS: u64 = 60;
/// The longest a REST call may take. A load through a residential proxy can
/// take several seconds.
const REST_TIMEOUT: Duration = Duration::from_secs(15);
const RECONNECT_FIRST: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// A password that never prints itself.
#[derive(Clone)]
pub struct NodePassword(String);

impl NodePassword {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for NodePassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

/// Where the node is.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub host: String,
    pub port: u16,
    /// `https`/`wss` instead of `http`/`ws`.
    pub secure: bool,
    pub password: NodePassword,
}

impl NodeConfig {
    fn rest(&self, path: &str) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        format!("{scheme}://{}:{}{path}", self.host, self.port)
    }

    fn websocket(&self) -> String {
        let scheme = if self.secure { "wss" } else { "ws" };
        format!("{scheme}://{}:{}/v4/websocket", self.host, self.port)
    }
}

/// Why a node call failed, in words for the log. Never holds the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeError {
    /// The websocket has not said `ready` yet: there is no session.
    NotReady,
    /// The request did not complete.
    Request(String),
    /// The node answered with an error status.
    Status(u16, String),
    /// The node's answer did not parse.
    Body(String),
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotReady => f.write_str("the Lavalink node is not connected"),
            Self::Request(e) => write!(f, "the Lavalink request failed: {e}"),
            Self::Status(code, body) => write!(f, "the Lavalink node answered {code}: {body}"),
            Self::Body(e) => write!(f, "the Lavalink node's answer did not parse: {e}"),
        }
    }
}

impl std::error::Error for NodeError {}

/// What the node says about one guild's player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEvent {
    /// The periodic `playerUpdate`.
    Update(PlayerState),
    Event(Box<Event>),
    /// The node's session was lost (it restarted, or did not resume): every
    /// player on it, and its voice connection, is gone.
    SessionLost,
}

/// A guild's subscription to its node events. Dropping it does not
/// unsubscribe; pass it to [`NodeApi::unsubscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscription(u64);

#[cfg(test)]
impl Subscription {
    pub(crate) fn fake() -> Self {
        Self(0)
    }
}

/// Everything the Lavalink player asks of a node.
#[async_trait]
pub trait NodeApi: Send + Sync + 'static {
    /// The websocket is up and has a session.
    fn ready(&self) -> bool;
    async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError>;
    /// Change `guild`'s player, creating it if need be.
    async fn update(&self, guild: GuildId, update: &PlayerUpdate) -> Result<(), NodeError>;
    async fn player(&self, guild: GuildId) -> Result<PlayerInfo, NodeError>;
    /// Destroy `guild`'s player, which also closes its voice connection.
    async fn destroy(&self, guild: GuildId) -> Result<(), NodeError>;
    /// `guild`'s events from now on, replacing any earlier subscriber.
    fn subscribe(&self, guild: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>);
    /// Stop `subscription`; a later subscriber for the same guild is kept.
    fn unsubscribe(&self, guild: GuildId, subscription: Subscription);
}

/// The body of `PATCH /v4/sessions/{session}`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionUpdate {
    resuming: bool,
    timeout: u64,
}

/// A real node.
pub struct Node {
    config: NodeConfig,
    http: reqwest::Client,
    /// The session of the websocket that is up now.
    live: RwLock<Option<String>>,
    /// The last session we had, for REST while the websocket reconnects and
    /// to resume it.
    last: RwLock<Option<String>>,
    guilds: DashMap<GuildId, (u64, UnboundedSender<NodeEvent>)>,
    next_subscription: AtomicU64,
    started: AtomicBool,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("host", &self.config.host)
            .field("port", &self.config.port)
            .field("ready", &self.ready())
            .finish_non_exhaustive()
    }
}

fn read<T: Clone>(lock: &RwLock<T>) -> T {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn write<T>(lock: &RwLock<T>, value: T) -> T {
    std::mem::replace(
        &mut *lock
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        value,
    )
}

/// The guild of a websocket message, or `None` for one that names none we
/// could hold.
fn guild_of(id: &str) -> Option<GuildId> {
    id.parse::<u64>().ok().filter(|n| *n != 0).map(GuildId::new)
}

impl Node {
    #[must_use]
    pub fn new(config: NodeConfig, http: reqwest::Client) -> Self {
        Self {
            config,
            http,
            live: RwLock::new(None),
            last: RwLock::new(None),
            guilds: DashMap::new(),
            next_subscription: AtomicU64::new(1),
            started: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn config(&self) -> &NodeConfig {
        &self.config
    }

    /// Connect the websocket as `user` (the bot), once per process; later
    /// calls do nothing. It reconnects by itself for as long as the process
    /// runs.
    pub fn start(self: &Arc<Self>, user: UserId) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let node = self.clone();
        tokio::spawn(async move { node.run(user).await });
    }

    async fn run(self: Arc<Self>, user: UserId) {
        let mut wait = RECONNECT_FIRST;
        loop {
            match self.connect_once(user).await {
                Ok(()) => {
                    tracing::warn!(host = %self.config.host, "the Lavalink websocket closed; reconnecting");
                    wait = RECONNECT_FIRST;
                },
                Err(error) => {
                    tracing::warn!(host = %self.config.host, %error, ?wait, "cannot reach the Lavalink node");
                },
            }
            write(&self.live, None);
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(RECONNECT_MAX);
        }
    }

    /// One websocket connection, read until it closes.
    async fn connect_once(&self, user: UserId) -> Result<(), String> {
        let mut request = self
            .config
            .websocket()
            .into_client_request()
            .map_err(|e| e.to_string())?;
        let mut password =
            HeaderValue::from_str(self.config.password.expose()).map_err(|e| e.to_string())?;
        password.set_sensitive(true);
        let headers = request.headers_mut();
        headers.insert(HeaderName::from_static("authorization"), password);
        headers.insert(
            HeaderName::from_static("user-id"),
            HeaderValue::from(user.get()),
        );
        headers.insert(
            HeaderName::from_static("client-name"),
            HeaderValue::from_static(concat!("CrackTunes/", env!("CARGO_PKG_VERSION"))),
        );
        if let Some(session) = read(&self.last) {
            if let Ok(value) = HeaderValue::from_str(&session) {
                headers.insert(HeaderName::from_static("session-id"), value);
            }
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| e.to_string())?;
        while let Some(message) = socket.next().await {
            match message.map_err(|e| e.to_string())? {
                Message::Text(text) => self.dispatch(text.as_str()),
                Message::Close(_) => break,
                _ => {},
            }
        }
        Ok(())
    }

    /// One websocket message.
    fn dispatch(&self, text: &str) {
        let incoming = match serde_json::from_str::<Incoming>(text) {
            Ok(incoming) => incoming,
            Err(error) => {
                tracing::warn!(%error, "a Lavalink message did not parse");
                return;
            },
        };
        match incoming {
            Incoming::Ready {
                resumed,
                session_id,
            } => self.on_ready(resumed, session_id),
            Incoming::PlayerUpdate { guild_id, state } => {
                if let Some(guild) = guild_of(&guild_id) {
                    self.send(guild, NodeEvent::Update(state));
                }
            },
            Incoming::Event(event) => {
                let guild = match event.as_ref() {
                    Event::TrackStartEvent { guild_id, .. }
                    | Event::TrackEndEvent { guild_id, .. }
                    | Event::TrackExceptionEvent { guild_id, .. }
                    | Event::TrackStuckEvent { guild_id, .. }
                    | Event::WebSocketClosedEvent { guild_id, .. } => guild_of(guild_id),
                    Event::Other => None,
                };
                if let Some(guild) = guild {
                    self.send(guild, NodeEvent::Event(event));
                }
            },
            Incoming::Stats | Incoming::Other => {},
        }
    }

    fn on_ready(&self, resumed: bool, session: String) {
        let previous = write(&self.last, Some(session.clone()));
        write(&self.live, Some(session.clone()));
        if resumed {
            tracing::info!(host = %self.config.host, "the Lavalink session resumed");
        } else {
            tracing::info!(host = %self.config.host, "connected to the Lavalink node");
            if previous.is_some() {
                for guild in self.guilds.iter() {
                    let _ = guild.value().1.send(NodeEvent::SessionLost);
                }
            }
        }
        // Ask the node to keep our players while the websocket is down.
        let (http, url, password) = (
            self.http.clone(),
            self.config.rest(&format!("/v4/sessions/{session}")),
            self.config.password.clone(),
        );
        tokio::spawn(async move {
            let sent = http
                .patch(url)
                .header(reqwest::header::AUTHORIZATION, password.expose())
                .timeout(REST_TIMEOUT)
                .json(&SessionUpdate {
                    resuming: true,
                    timeout: RESUME_TIMEOUT_SECS,
                })
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            if let Err(error) = sent {
                tracing::warn!(%error, "could not make the Lavalink session resumable");
            }
        });
    }

    fn send(&self, guild: GuildId, event: NodeEvent) {
        if let Some(subscriber) = self.guilds.get(&guild) {
            let _ = subscriber.value().1.send(event);
        }
    }

    fn session(&self) -> Result<String, NodeError> {
        read(&self.last).ok_or(NodeError::NotReady)
    }

    fn player_url(&self, guild: GuildId) -> Result<String, NodeError> {
        let session = self.session()?;
        Ok(self
            .config
            .rest(&format!("/v4/sessions/{session}/players/{guild}")))
    }

    /// Send `request` with the password; the body of a success, or the error.
    async fn call(&self, request: reqwest::RequestBuilder) -> Result<String, NodeError> {
        let response = request
            .header(
                reqwest::header::AUTHORIZATION,
                self.config.password.expose(),
            )
            .timeout(REST_TIMEOUT)
            .send()
            .await
            .map_err(|e| NodeError::Request(e.without_url().to_string()))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| NodeError::Request(e.without_url().to_string()))?;
        if status.is_success() {
            Ok(body)
        } else {
            let mut body = body;
            body.truncate(300);
            Err(NodeError::Status(status.as_u16(), body))
        }
    }
}

#[async_trait]
impl NodeApi for Node {
    fn ready(&self) -> bool {
        read(&self.live).is_some()
    }

    async fn load(&self, identifier: &str) -> Result<LoadResult, NodeError> {
        let body = self
            .call(
                self.http
                    .get(self.config.rest("/v4/loadtracks"))
                    .query(&[("identifier", identifier)]),
            )
            .await?;
        serde_json::from_str(&body).map_err(|e| NodeError::Body(e.to_string()))
    }

    async fn update(&self, guild: GuildId, update: &PlayerUpdate) -> Result<(), NodeError> {
        let url = self.player_url(guild)?;
        self.call(
            self.http
                .patch(url)
                .query(&[("noReplace", "false")])
                .json(update),
        )
        .await
        .map(|_| ())
    }

    async fn player(&self, guild: GuildId) -> Result<PlayerInfo, NodeError> {
        let url = self.player_url(guild)?;
        let body = self.call(self.http.get(url)).await?;
        serde_json::from_str(&body).map_err(|e| NodeError::Body(e.to_string()))
    }

    async fn destroy(&self, guild: GuildId) -> Result<(), NodeError> {
        let url = self.player_url(guild)?;
        self.call(self.http.delete(url)).await.map(|_| ())
    }

    fn subscribe(&self, guild: GuildId) -> (Subscription, UnboundedReceiver<NodeEvent>) {
        let id = self.next_subscription.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = unbounded_channel();
        self.guilds.insert(guild, (id, tx));
        (Subscription(id), rx)
    }

    fn unsubscribe(&self, guild: GuildId, subscription: Subscription) {
        self.guilds
            .remove_if(&guild, |_, (id, _)| *id == subscription.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> Node {
        Node::new(
            NodeConfig {
                host: "lavalink".into(),
                port: 2333,
                secure: false,
                password: NodePassword::new("hunter2"),
            },
            reqwest::Client::new(),
        )
    }

    #[test]
    fn urls_follow_the_scheme() {
        let mut config = node().config.clone();
        assert_eq!(config.rest("/version"), "http://lavalink:2333/version");
        assert_eq!(config.websocket(), "ws://lavalink:2333/v4/websocket");
        config.secure = true;
        assert_eq!(config.rest("/version"), "https://lavalink:2333/version");
        assert_eq!(config.websocket(), "wss://lavalink:2333/v4/websocket");
    }

    #[test]
    fn the_password_never_prints() {
        let node = node();
        assert!(!format!("{:?}", node.config).contains("hunter2"));
        assert!(!format!("{node:?}").contains("hunter2"));
    }

    #[test]
    fn rest_waits_for_a_session() {
        let node = node();
        assert!(!node.ready());
        assert_eq!(node.player_url(GuildId::new(7)), Err(NodeError::NotReady));
    }

    #[tokio::test]
    async fn messages_reach_their_guild_and_a_lost_session_reaches_every_guild() {
        let node = node();
        let (_, mut seven) = node.subscribe(GuildId::new(7));
        let (_, mut eight) = node.subscribe(GuildId::new(8));
        node.dispatch(r#"{"op":"ready","resumed":false,"sessionId":"a"}"#);
        assert!(node.ready());
        assert_eq!(
            node.player_url(GuildId::new(7)).as_deref(),
            Ok("http://lavalink:2333/v4/sessions/a/players/7")
        );
        node.dispatch(
            r#"{"op":"playerUpdate","guildId":"7","state":{"time":1,"position":1500,"connected":true,"ping":3}}"#,
        );
        assert_eq!(
            seven.try_recv(),
            Ok(NodeEvent::Update(PlayerState {
                position: 1500,
                connected: true
            }))
        );
        assert!(eight.try_recv().is_err());
        // A first session loses nothing; a fresh one after it loses every player.
        node.dispatch(r#"{"op":"ready","resumed":true,"sessionId":"a"}"#);
        assert!(seven.try_recv().is_err());
        node.dispatch(r#"{"op":"ready","resumed":false,"sessionId":"b"}"#);
        assert_eq!(seven.try_recv(), Ok(NodeEvent::SessionLost));
        assert_eq!(eight.try_recv(), Ok(NodeEvent::SessionLost));
    }

    #[test]
    fn an_old_subscription_does_not_unsubscribe_a_newer_one() {
        let node = node();
        let guild = GuildId::new(7);
        let (old, _old_rx) = node.subscribe(guild);
        let (_new, mut new_rx) = node.subscribe(guild);
        node.unsubscribe(guild, old);
        node.send(guild, NodeEvent::SessionLost);
        assert_eq!(new_rx.try_recv(), Ok(NodeEvent::SessionLost));
    }
}
