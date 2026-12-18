//! The parts of the Lavalink v4 protocol CrackTunes speaks, as typed serde.
//!
//! Only what the player needs: load a track, set a guild's player (track,
//! voice, volume, pause, position), read its position, destroy it, and the
//! websocket's `ready`, `playerUpdate` and `event` messages. Everything else
//! the node sends (`stats`, plugin fields) is read and ignored.
//!
//! Reference: <https://lavalink.dev/api/> (v4).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A track as the node describes it. `encoded` is the node's opaque handle,
/// the one thing needed to play it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub encoded: String,
    pub info: TrackInfo,
    /// What we attached when we played it; empty for a track fresh from
    /// `loadtracks`.
    #[serde(default)]
    pub user_data: UserData,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub identifier: String,
    pub is_seekable: bool,
    pub author: String,
    /// Milliseconds.
    pub length: u64,
    pub is_stream: bool,
    pub title: String,
    #[serde(default)]
    pub uri: Option<String>,
    /// The thumbnail, when the source has one.
    #[serde(default)]
    pub artwork_url: Option<String>,
    pub source_name: String,
}

/// The data CrackTunes attaches to a track it plays: the queue entry's id,
/// echoed back in every event about that track.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crack_id: Option<Uuid>,
}

/// `GET /v4/loadtracks`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "loadType", content = "data", rename_all = "camelCase")]
pub enum LoadResult {
    Track(Track),
    Playlist(Playlist),
    Search(Vec<Track>),
    Empty(Empty),
    Error(Exception),
}

/// `empty`'s data is `{}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Empty {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub info: PlaylistInfo,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfo {
    pub name: String,
    /// `-1` when the link named no track.
    pub selected_track: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exception {
    #[serde(default)]
    pub message: Option<String>,
    pub severity: Severity,
    #[serde(default)]
    pub cause: Option<String>,
}

impl Exception {
    /// One line for the log and the failure's error text.
    #[must_use]
    pub fn describe(&self) -> String {
        match (&self.message, &self.cause) {
            (Some(m), Some(c)) => format!("{m} ({c})"),
            (Some(m), None) => m.clone(),
            (None, Some(c)) => c.clone(),
            (None, None) => format!("a {:?} Lavalink exception with no message", self.severity),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Severity {
    Common,
    Suspicious,
    Fault,
}

impl LoadResult {
    /// The one track to play: a track, a search's first result, or a
    /// playlist's selected track (else its first). `Err` says why there is
    /// none, in words for the log.
    ///
    /// # Errors
    /// Nothing matched, or the node could not load it.
    pub fn into_track(self) -> Result<Track, String> {
        match self {
            Self::Track(track) => Ok(track),
            Self::Search(tracks) => tracks
                .into_iter()
                .next()
                .ok_or_else(|| "Lavalink found nothing for the search".to_owned()),
            Self::Playlist(Playlist { info, tracks }) => {
                let at = usize::try_from(info.selected_track).unwrap_or(0);
                let mut tracks = tracks;
                if at < tracks.len() {
                    Ok(tracks.swap_remove(at))
                } else {
                    tracks
                        .into_iter()
                        .next()
                        .ok_or_else(|| "Lavalink loaded an empty playlist".to_owned())
                }
            },
            Self::Empty(_) => Err("Lavalink found nothing to play".to_owned()),
            Self::Error(e) => Err(e.describe()),
        }
    }
}

/// The body of `PATCH /v4/sessions/{session}/players/{guild}`. Every field is
/// optional: only what is set changes.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<UpdateTrack>,
    /// Milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
    /// 0 to 1000; 100 is the track's own level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<VoiceState>,
}

/// `track` in a player update. `encoded: None` serializes as `null`, which
/// stops the player.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTrack {
    pub encoded: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_data: Option<UserData>,
}

/// Discord's voice session, handed to the node. The token is a secret.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceState {
    pub token: String,
    pub endpoint: String,
    pub session_id: String,
    /// Needed by nodes with DAVE (voice end-to-end encryption) support;
    /// older v4 nodes ignore it.
    pub channel_id: String,
}

impl std::fmt::Debug for VoiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceState")
            .field("endpoint", &self.endpoint)
            .field("session_id", &self.session_id)
            .field("channel_id", &self.channel_id)
            .finish_non_exhaustive()
    }
}

/// `GET /v4/sessions/{session}/players/{guild}`: only what we read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerInfo {
    #[serde(default)]
    pub track: Option<Track>,
    pub state: PlayerState,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerState {
    /// Milliseconds into the track.
    #[serde(default)]
    pub position: u64,
    #[serde(default)]
    pub connected: bool,
}

/// A message on the node's websocket.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Incoming {
    #[serde(rename_all = "camelCase")]
    Ready {
        resumed: bool,
        session_id: String,
    },
    #[serde(rename_all = "camelCase")]
    PlayerUpdate {
        guild_id: String,
        state: PlayerState,
    },
    Stats,
    Event(Box<Event>),
    /// An op this client does not know.
    #[serde(other)]
    Other,
}

/// An `event` message.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename_all = "camelCase")]
    TrackStartEvent { guild_id: String, track: Track },
    #[serde(rename_all = "camelCase")]
    TrackEndEvent {
        guild_id: String,
        track: Track,
        reason: EndReason,
    },
    #[serde(rename_all = "camelCase")]
    TrackExceptionEvent {
        guild_id: String,
        track: Track,
        exception: Exception,
    },
    #[serde(rename_all = "camelCase")]
    TrackStuckEvent {
        guild_id: String,
        track: Track,
        threshold_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    WebSocketClosedEvent {
        guild_id: String,
        code: u32,
        reason: String,
        by_remote: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EndReason {
    Finished,
    LoadFailed,
    Stopped,
    Replaced,
    Cleanup,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shapes copied from the v4 API reference.
    const TRACK: &str = r#"{
        "encoded": "QAAAjQIAJVJpY2sgQXN0bGV5",
        "info": {
            "identifier": "dQw4w9WgXcQ",
            "isSeekable": true,
            "author": "RickAstleyVEVO",
            "length": 212000,
            "isStream": false,
            "position": 0,
            "title": "Rick Astley - Never Gonna Give You Up",
            "uri": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "artworkUrl": "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg",
            "isrc": null,
            "sourceName": "youtube"
        },
        "pluginInfo": {},
        "userData": {}
    }"#;

    fn track() -> Track {
        serde_json::from_str(TRACK).expect("a v4 track")
    }

    #[test]
    fn a_track_load_reads_its_track() {
        let json = format!(r#"{{"loadType":"track","data":{TRACK}}}"#);
        let loaded: LoadResult = serde_json::from_str(&json).expect("a track load");
        assert_eq!(loaded.into_track(), Ok(track()));
    }

    #[test]
    fn a_search_plays_its_first_result_and_an_empty_one_says_so() {
        let json = format!(r#"{{"loadType":"search","data":[{TRACK},{TRACK}]}}"#);
        let loaded: LoadResult = serde_json::from_str(&json).expect("a search");
        assert_eq!(loaded.into_track(), Ok(track()));
        let none: LoadResult =
            serde_json::from_str(r#"{"loadType":"search","data":[]}"#).expect("an empty search");
        assert!(none.into_track().is_err());
        let empty: LoadResult =
            serde_json::from_str(r#"{"loadType":"empty","data":{}}"#).expect("empty");
        assert!(empty.into_track().is_err());
    }

    #[test]
    fn a_playlist_plays_its_selected_track_or_its_first() {
        let json = |selected: i64| {
            format!(
                r#"{{"loadType":"playlist","data":{{"info":{{"name":"p","selectedTrack":{selected}}},"pluginInfo":{{}},"tracks":[{TRACK}]}}}}"#
            )
        };
        for selected in [-1, 0, 7] {
            let loaded: LoadResult = serde_json::from_str(&json(selected)).expect("a playlist");
            assert_eq!(loaded.into_track(), Ok(track()), "selected {selected}");
        }
    }

    #[test]
    fn a_load_error_carries_its_message() {
        let loaded: LoadResult = serde_json::from_str(
            r#"{"loadType":"error","data":{"message":"This video requires login.","severity":"common","cause":"FriendlyException"}}"#,
        )
        .expect("an error load");
        assert_eq!(
            loaded.into_track(),
            Err("This video requires login. (FriendlyException)".to_owned())
        );
    }

    #[test]
    fn a_player_update_sends_only_what_is_set() {
        let id = Uuid::nil();
        let play = PlayerUpdate {
            track: Some(UpdateTrack {
                encoded: Some("abc".into()),
                user_data: Some(UserData { crack_id: Some(id) }),
            }),
            paused: Some(false),
            ..PlayerUpdate::default()
        };
        assert_eq!(
            serde_json::to_string(&play).expect("json"),
            format!(
                r#"{{"track":{{"encoded":"abc","userData":{{"crackId":"{id}"}}}},"paused":false}}"#
            )
        );
        let stop = PlayerUpdate {
            track: Some(UpdateTrack {
                encoded: None,
                user_data: None,
            }),
            ..PlayerUpdate::default()
        };
        assert_eq!(
            serde_json::to_string(&stop).expect("json"),
            r#"{"track":{"encoded":null}}"#
        );
    }

    #[test]
    fn a_voice_state_never_prints_its_token() {
        let voice = VoiceState {
            token: "secret-token".into(),
            endpoint: "e".into(),
            session_id: "s".into(),
            channel_id: "1".into(),
        };
        assert!(!format!("{voice:?}").contains("secret-token"));
        assert_eq!(
            serde_json::to_string(&voice).expect("json"),
            r#"{"token":"secret-token","endpoint":"e","sessionId":"s","channelId":"1"}"#
        );
    }

    #[test]
    fn websocket_messages_parse() {
        let ready: Incoming = serde_json::from_str(
            r#"{"op":"ready","resumed":false,"sessionId":"la3kfsdf5eafe848"}"#,
        )
        .expect("ready");
        assert_eq!(
            ready,
            Incoming::Ready {
                resumed: false,
                session_id: "la3kfsdf5eafe848".into()
            }
        );
        let update: Incoming = serde_json::from_str(
            r#"{"op":"playerUpdate","guildId":"817327181659111454","state":{"time":1500467109,"position":60000,"connected":true,"ping":50}}"#,
        )
        .expect("playerUpdate");
        assert_eq!(
            update,
            Incoming::PlayerUpdate {
                guild_id: "817327181659111454".into(),
                state: PlayerState {
                    position: 60000,
                    connected: true
                }
            }
        );
        let stats: Incoming =
            serde_json::from_str(r#"{"op":"stats","players":1,"playingPlayers":1,"uptime":123}"#)
                .expect("stats");
        assert_eq!(stats, Incoming::Stats);
        let unknown: Incoming = serde_json::from_str(r#"{"op":"somethingNew"}"#).expect("other");
        assert_eq!(unknown, Incoming::Other);
    }

    #[test]
    fn events_parse() {
        let end: Incoming = serde_json::from_str(&format!(
            r#"{{"op":"event","type":"TrackEndEvent","guildId":"1","track":{TRACK},"reason":"loadFailed"}}"#
        ))
        .expect("end");
        assert!(matches!(
            end,
            Incoming::Event(event) if matches!(*event, Event::TrackEndEvent {
                reason: EndReason::LoadFailed,
                ..
            })
        ));
        let exception: Incoming = serde_json::from_str(&format!(
            r#"{{"op":"event","type":"TrackExceptionEvent","guildId":"1","track":{TRACK},"exception":{{"message":"boom","severity":"fault","cause":"x"}}}}"#
        ))
        .expect("exception");
        assert!(matches!(
            exception,
            Incoming::Event(event) if matches!(*event, Event::TrackExceptionEvent { .. })
        ));
        let closed: Incoming = serde_json::from_str(
            r#"{"op":"event","type":"WebSocketClosedEvent","guildId":"1","code":4006,"reason":"Your session is no longer valid.","byRemote":true}"#,
        )
        .expect("closed");
        assert!(matches!(
            closed,
            Incoming::Event(event) if matches!(*event, Event::WebSocketClosedEvent { code: 4006, .. })
        ));
        let other: Incoming =
            serde_json::from_str(r#"{"op":"event","type":"SomePluginEvent","guildId":"1"}"#)
                .expect("plugin event");
        assert_eq!(other, Incoming::Event(Box::new(Event::Other)));
    }
}
