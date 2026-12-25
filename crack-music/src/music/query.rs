use crate::music::{
    player::{PlayLink, PlaySource},
    songbird_player::warm_input,
};
use crate::sources::lyra::{resolve_lyra, LyraResolution};
use crate::sources::proxy_fallback::with_proxy_fallback;
use crate::sources::youtube::search_query_to_source_and_metadata;
use crate::{http_utils, sources::sleevenote};
use colored::Colorize;
use crack_common::{
    errors::{CrackedError, Error},
    messages::LYRA_NOTHING_PLAYABLE,
    CrackedResult,
};
use crack_types::metadata::{search_result_to_aux_metadata, video_info_to_aux_metadata};
use crack_types::{
    all_search_text, ytdl_for_url, Hint, NewAuxMetadata, QueryType, MUSIC_SEARCH_SUFFIX,
};
use itertools::Itertools;
use rand::seq::SliceRandom as _;
use rusty_ytdl::search::{SearchOptions, SearchType, YouTube};
use rusty_ytdl::{RequestOptions, Video, VideoOptions};
use songbird::input::{AuxMetadata, Compose as _, Input as SongbirdInput, YoutubeDl};
use std::process::{Output, Stdio};
use tokio::process::Command;

pub const PLAYLIST_SEARCH_LIMIT: u64 = 30;

/// Default cap on playlist entries pulled in when playing a playlist link;
/// `playlist_limit` in cracktunes.toml overrides it (see
/// `BotConfig::get_playlist_limit`).
///
/// `/play` and `/playnext` read the playlist's own pages
/// (`resolve_playlist_limit`), about 100 entries per request (~600 ms each),
/// so the cap costs one request per ~100 entries rather than one lookup per
/// track. A Spotify or Lyra listing costs a search per song.
pub const DEFAULT_PLAYLIST_LIMIT: u64 = 300;

#[derive(Clone, Debug)]
pub struct NewQueryType(pub crack_types::QueryType);

/// Newtype for [`QueryType`] to implement From for [`QueryType`].
impl From<crack_types::QueryType> for NewQueryType {
    fn from(q: crack_types::QueryType) -> Self {
        NewQueryType(q)
    }
}

/// HACK
impl From<NewQueryType> for crack_types::QueryType {
    fn from(q: NewQueryType) -> Self {
        let NewQueryType(qt) = q;
        match qt {
            QueryType::Keywords(keywords) => crack_types::QueryType::Keywords(keywords),
            QueryType::Song(song) => crack_types::QueryType::Song(song),
            QueryType::Songs(songs) => crack_types::QueryType::Songs(songs),
            QueryType::VideoLink(url) => crack_types::QueryType::VideoLink(url),
            QueryType::PlaylistLink(url) => crack_types::QueryType::PlaylistLink(url),
            QueryType::File(file) => crack_types::QueryType::File(file),
            QueryType::NewYoutubeDl((src, metadata)) => {
                crack_types::QueryType::NewYoutubeDl((src, metadata))
            },
            QueryType::None => crack_types::QueryType::None,
        }
    }
}

impl NewQueryType {
    /// Build a query string from the query type.
    pub fn build_query(&self) -> Option<String> {
        let base = self.build_query_base();
        base.map(|x| format!("{} {}", x, MUSIC_SEARCH_SUFFIX))
    }

    pub fn build_query_base(&self) -> Option<String> {
        let NewQueryType(qt) = self;
        match qt {
            QueryType::Keywords(keywords) => Some(keywords.clone()),
            QueryType::Song(song) => Some(song.search_text()),
            QueryType::Songs(songs) => Some(all_search_text(songs)),
            QueryType::VideoLink(url) => Some(url.clone()),
            QueryType::PlaylistLink(url) => Some(url.to_string()),
            QueryType::File(file) => Some(file.url.to_string()),
            QueryType::NewYoutubeDl((_src, metadata)) => metadata.source_url.clone(),
            QueryType::None => None,
        }
    }

    // FIXME: Do you want to have a reqwest client we keep around and pass into
    // this instead of creating a new one every time?
    // FIXME: This is super expensive, literally we need to do this a lot better.
    pub async fn get_download_status_and_filename(
        &self,
        mp3: bool,
    ) -> Result<(bool, String), Error> {
        // FIXME: Don't hardcode this.
        let prefix = "/data/downloads";
        let extension = if mp3 { "mp3" } else { "webm" };
        //let client = http_utils::get_client().clone();
        // tracing::warn!("query_type: {:?}", query_type);
        let NewQueryType(qt) = self;
        match qt {
            QueryType::VideoLink(url) => {
                tracing::warn!("Mode::Download, QueryType::VideoLink");
                let (output, metadata) = download_file_ytdlp(url, mp3).await?;
                let status = output.status.success();
                let url = metadata.source_url.unwrap();
                let file_name = format!(
                    "{}/{} [{}].{}",
                    prefix,
                    metadata.title.unwrap(),
                    url.split('=').next_back().unwrap(),
                    extension,
                );
                Ok((status, file_name))
            },
            QueryType::NewYoutubeDl((_src, metadata)) => {
                tracing::warn!("Mode::Download, QueryType::NewYoutubeDl");
                let url = metadata.source_url.as_ref().unwrap();
                let file_name = format!(
                    "{}/{} [{}].{}",
                    prefix,
                    metadata.title.as_ref().unwrap(),
                    url.split('=').next_back().unwrap(),
                    extension,
                );
                tracing::warn!("file_name: {}", file_name);
                let (output, _metadata) = download_file_ytdlp(url, mp3).await?;
                let status = output.status.success();
                Ok((status, file_name))
            },
            QueryType::Keywords(query) => {
                tracing::warn!("In Keywords");
                let mut ytdl =
                    YoutubeDl::new_search(http_utils::get_client_old().clone(), query.clone());
                let metadata = ytdl.aux_metadata().await?;
                let url = metadata.source_url.ok_or(CrackedError::EmptySearchResult)?;
                let (output, metadata) = download_file_ytdlp(&url, mp3).await?;

                let file_name = format!(
                    "{}/{} [{}].{}",
                    prefix,
                    metadata.title.unwrap(),
                    url.split('=').next_back().unwrap(),
                    extension,
                );
                let status = output.status.success();
                Ok((status, file_name))
            },
            QueryType::File(file) => {
                tracing::warn!("In File");
                Ok((true, file.url.to_owned().to_string()))
            },
            QueryType::PlaylistLink(url) => {
                tracing::warn!("In PlaylistLink");
                let (output, metadata) = download_file_ytdlp(url, mp3).await?;
                let file_name = format!(
                    "{}/{} [{}].{}",
                    prefix,
                    metadata.title.unwrap(),
                    url.split('=').next_back().unwrap(),
                    extension,
                );
                let status = output.status.success();
                Ok((status, file_name))
            },
            QueryType::Song(song) => {
                let words = NewQueryType(QueryType::Keywords(song.search_text()));
                Box::pin(words.get_download_status_and_filename(mp3)).await
            },
            QueryType::Songs(songs) => {
                tracing::warn!("In Songs");
                let mut ytdl = YoutubeDl::new_search(
                    http_utils::get_client_old().clone(),
                    all_search_text(songs),
                );
                tracing::warn!("ytdl: {:?}", ytdl);
                let metadata = ytdl.aux_metadata().await?;
                // Download the hit, not the search: `download_file_ytdlp` takes a link.
                let url = metadata
                    .source_url
                    .clone()
                    .ok_or(CrackedError::EmptySearchResult)?;
                let (output, _metadata) = download_file_ytdlp(&url, mp3).await?;
                let file_name = format!(
                    "{}/{} [{}].{}",
                    prefix,
                    metadata.title.unwrap(),
                    url.split('=').next_back().unwrap(),
                    extension,
                );
                let status = output.status.success();
                Ok((status, file_name))
            },
            QueryType::None => Err(Box::new(CrackedError::Other("No query provided!"))),
        }
    }

    pub async fn get_track_metadata(
        &self,
        ytclient: YouTube,
        reqclient: reqwest::Client,
    ) -> CrackedResult<Vec<NewAuxMetadata>> {
        let NewQueryType(qt) = self;
        match qt {
            QueryType::VideoLink(query) => {
                let video_options = VideoOptions {
                    request_options: RequestOptions {
                        client: Some(reqclient.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let video = Video::new_with_options(query.clone(), video_options)?;
                let video_info = video.get_info().await?;
                let metadata = video_info_to_aux_metadata(&video_info);

                Ok(vec![NewAuxMetadata(metadata)])
            },
            QueryType::Keywords(query) => ytclient
                .search_one(crack_types::search_text(query), None)
                .await?
                .map(NewAuxMetadata::from)
                .map(|metadata| vec![metadata])
                .ok_or(CrackedError::Other("No search results found!")),
            QueryType::File(_file) => {
                // FIXME: Maybe try to parse some metadata from the file?
                Ok(vec![NewAuxMetadata::default()])
            },
            QueryType::NewYoutubeDl(_data) => {
                // FIXME: Maybe just throw an error? This doesn't really make since because it's a different yt client...
                Ok(vec![])
            },
            QueryType::PlaylistLink(url) => {
                // FIXME: What limit should we use?
                let search_options = SearchOptions {
                    limit: 30,
                    search_type: SearchType::Playlist,
                    ..Default::default()
                };

                let search_results = ytclient
                    .search(crack_types::search_text(url), Some(&search_options))
                    .await?;
                Ok(search_results
                    .into_iter()
                    .map(NewAuxMetadata::from)
                    .collect_vec())
            },
            QueryType::Song(song) => {
                let words = NewQueryType(QueryType::Keywords(song.search_text()));
                Box::pin(words.get_track_metadata(ytclient, reqclient)).await
            },
            QueryType::Songs(songs) => {
                let mut metadatas = Vec::with_capacity(songs.len());
                for song in songs {
                    let res = ytclient
                        .search_one(crack_types::search_text(&song.search_text()), None)
                        .await?
                        .unwrap();
                    let my_metadata = search_result_to_aux_metadata(&res);
                    let my_metadata = NewAuxMetadata(my_metadata);
                    metadatas.push(my_metadata);
                }
                Ok(metadatas)
            },
            QueryType::None => unimplemented!(),
        }
    }

    /// Get what to play and the metadata for a given query type. This is the
    /// expensive part: the already-resolved input rides along in the
    /// [`PlaySource`] as its warm input.
    pub async fn get_track_source_and_metadata(
        &self,
        client: Option<reqwest::Client>,
    ) -> CrackedResult<(PlaySource, Vec<NewAuxMetadata>)> {
        use colored::Colorize;
        let client = client.unwrap_or_else(|| http_utils::get_client().clone());
        let client_old = http_utils::get_client_old().clone();
        tracing::warn!("{}", format!("query_type: {:?}", self).red());
        let NewQueryType(qt) = self;
        match qt {
            QueryType::VideoLink(url) => {
                tracing::warn!("In VideoLink");
                // The gate bites at metadata resolve, so fetch metadata through the wrapper.
                let mut input =
                    with_proxy_fallback(ytdl_for_url(client_old, url)?.into(), url.clone());
                let metadata = match &mut input {
                    SongbirdInput::Lazy(c) => c.aux_metadata().await?,
                    _ => unreachable!("ytdl_for_url produces Input::Lazy"),
                };
                // let client = crate::http_utils::get_client();
                // let search =
                //     crate::sources::youtube::get_rusty_search(client.clone(), query.clone())
                //         .await?;
                // search.
                // This call, this is what does all the work
                // let mut input = self.get_query_source(client.clone());
                // let metadata = input
                //     .aux_metadata()
                //     .await
                //     .map_err(CrackedError::AuxMetadataError)?;
                let my_metadata = NewAuxMetadata(metadata);
                Ok((
                    PlaySource::warmed(PlayLink::Url(url.clone()), warm_input(input)),
                    vec![my_metadata],
                ))
            },
            QueryType::Keywords(query) => {
                tracing::warn!("In Keywords");
                // 🪤 This is `ready_query`'s fallback for when `ct_client` fails, so it
                // must not depend on rusty_ytdl alone: it asks yt-dlp when rusty_ytdl
                // can't answer. It once searched with rusty_ytdl only, and a rusty_ytdl
                // failure failed both paths.
                let (source, metadata) =
                    search_query_to_source_and_metadata(client.clone(), query.clone()).await?;
                Ok((wrap_source_with_top_url(source, &metadata), metadata))
                // let mut ytdl = YoutubeDl::new_search(client, query.clone());
                // let metadata = ytdl.aux_metadata().await?;
                // let my_metadata = NewAuxMetadata(metadata);
                // Ok((ytdl.into(), vec![my_metadata]))
            },
            QueryType::File(file) => {
                tracing::warn!("In File");
                Ok((
                    PlaySource::direct(file.url.to_string()),
                    vec![NewAuxMetadata::default()],
                ))
            },
            QueryType::NewYoutubeDl(data) => {
                let (ytdl, aux_metadata) = data.clone();
                let metadata = vec![NewAuxMetadata(aux_metadata)];
                let title = metadata[0].0.title.clone().unwrap_or_default();
                Ok((warmed_source(ytdl.into(), &metadata, &title), metadata))
            },
            QueryType::PlaylistLink(url) => {
                tracing::warn!("In PlaylistLink");
                let req_options = RequestOptions {
                    client: Some(client.clone()),
                    ..Default::default()
                };
                let rusty_ytdl = YouTube::new_with_options(&req_options)?;
                let search_options = SearchOptions {
                    limit: PLAYLIST_SEARCH_LIMIT,
                    search_type: SearchType::Playlist,
                    ..Default::default()
                };

                let res = rusty_ytdl
                    .search(crack_types::search_text(url), Some(&search_options))
                    .await?;
                let mut metadata = Vec::with_capacity(res.len());
                for r in res {
                    metadata.push(NewAuxMetadata(search_result_to_aux_metadata(&r)));
                }
                // yt-dlp plays it, never rusty_ytdl: see `source_for_search_hit`.
                let input = ytdl_for_url(client_old, url)?.into();
                Ok((
                    PlaySource::warmed(PlayLink::Url(url.clone()), warm_input(input)),
                    metadata,
                ))
            },
            QueryType::Song(song) => {
                let words = NewQueryType(QueryType::Keywords(song.search_text()));
                Box::pin(words.get_track_source_and_metadata(Some(client))).await
            },
            QueryType::Songs(songs) => {
                tracing::warn!("In Songs");
                let mut ytdl = YoutubeDl::new_search(client_old.clone(), all_search_text(songs));
                tracing::warn!("ytdl: {:?}", ytdl);
                let metdata = match ytdl.aux_metadata().await {
                    Ok(metadata) => metadata,
                    Err(e) => {
                        tracing::error!("yt-dlp error: {}", e);
                        return Err(CrackedError::AudioStream(e));
                    },
                };
                let metadata = vec![NewAuxMetadata(metdata)];
                Ok((
                    warmed_source(ytdl.into(), &metadata, &all_search_text(songs)),
                    metadata,
                ))
            },
            QueryType::None => unimplemented!(),
        }
    }
}

/// Download a file and upload it as an mp3.
async fn download_file_ytdlp_mp3(url: &str) -> Result<(Output, AuxMetadata), Error> {
    let metadata = ytdl_for_url(http_utils::get_client_old().clone(), url)?
        .aux_metadata()
        .await?;

    let args = [
        "--extract-audio",
        "--audio-format",
        "mp3",
        "--audio-quality",
        "0",
        // `--` so the URL can never be read as an option.
        "--",
        url,
    ];
    let child = Command::new("yt-dlp")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    tracing::warn!("yt-dlp");

    let output = child.wait_with_output().await?;
    Ok((output, metadata))
}

/// Download a file and upload it as an attachment.
async fn download_file_ytdlp(url: &str, mp3: bool) -> Result<(Output, AuxMetadata), Error> {
    if mp3 || url.contains("youtube.com") {
        return download_file_ytdlp_mp3(url).await;
    }

    let metadata = ytdl_for_url(http_utils::get_client_old().clone(), url)?
        .aux_metadata()
        .await?;

    // `--` so the URL can never be read as an option.
    let child = Command::new("yt-dlp")
        .arg("--")
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    tracing::warn!("yt-dlp");

    let output = child.wait_with_output().await?;
    Ok((output, metadata))
}

/// Resolve a Spotify link into the songs to look for on YouTube.
///
/// The counts are logged rather than dropped: a playlist that resolved 3 of 40
/// items is not the same event as one that simply has 3 songs.
///
/// A shortfall comes back beside the query rather than being logged and
/// forgotten. Since sleevenote serves partial listings, a link that used to
/// fail outright now succeeds quietly missing songs, and the room has no way to
/// know unless we say so.
///
/// Only the first `limit` songs are kept, as for YouTube and Lyra listings; a
/// cut comes back as [`ListingCap`] so the reply can say so.
pub async fn spotify_query(url: &str, limit: u64) -> Result<SpotifyQuery, CrackedError> {
    let resolution = sleevenote::resolve_spotify(url).await?;
    tracing::info!(
        "{}: {} {} -> {} playable, {} unresolved, {} episode(s) skipped",
        "spotify".blue(),
        resolution.media_type.noun(),
        resolution.name.underline().bright_blue(),
        resolution.len(),
        resolution.unresolved,
        resolution.episodes_skipped,
    );
    let shortfall = ListingShortfall::of(&resolution);
    let mut songs = resolution.hints();
    let cap = ListingCap::apply(&mut songs, limit);
    if let Some(cap) = cap {
        tracing::info!(
            "{}: listing cut to the first {} of {} songs (playlist_limit)",
            "spotify".blue(),
            cap.kept,
            cap.total,
        );
    }
    let query = songs_query(songs);
    Ok(SpotifyQuery {
        query,
        shortfall,
        cap,
    })
}

/// The query for a listing's songs. One song is [`QueryType::Song`], not a
/// list of one: the reply is built from the query type, and a single track
/// must not be announced as a playlist.
fn songs_query(mut songs: Vec<Hint>) -> QueryType {
    if songs.len() == 1 {
        QueryType::Song(songs.swap_remove(0))
    } else {
        QueryType::Songs(songs)
    }
}

/// What [`spotify_query`] made of a link: the query, and what is worth saying
/// about the listing it came from.
#[derive(Debug)]
pub struct SpotifyQuery {
    pub query: QueryType,
    pub shortfall: Option<ListingShortfall>,
    pub cap: Option<ListingCap>,
}

/// A listing cut to the bot's `playlist_limit`.
///
/// Spotify listings used to go through whole: a 1,000-song playlist reserved
/// 1,000 places and ran 1,000 YouTube searches through the bot-wide resolver,
/// while YouTube and Lyra listings were already cut at the limit. Only
/// constructed when something was cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListingCap {
    /// Songs kept: the first `kept` in listing order.
    pub kept: usize,
    /// Playable songs the listing held.
    pub total: usize,
}

impl ListingCap {
    /// Cut `songs` to its first `limit` entries, and say so if anything went.
    ///
    /// A limit of zero is treated as one: a listing never resolves to nothing
    /// because of the cap, which would read as "nothing playable".
    pub fn apply<T>(songs: &mut Vec<T>, limit: u64) -> Option<Self> {
        let total = songs.len();
        let kept = usize::try_from(limit).unwrap_or(usize::MAX).max(1);
        if total <= kept {
            return None;
        }
        songs.truncate(kept);
        Some(Self { kept, total })
    }
}

/// Resolve a Lyra link to a query.
///
/// A song is one search and a listing is one search per track, as for Spotify.
/// A listing Lyra imported from Spotify is handed to [`spotify_query`], so its
/// shortfall comes back too; every other shortfall is `None`.
///
/// # Errors
/// Whatever [`resolve_lyra`] or [`spotify_query`] refuses with, or
/// `LYRA_NOTHING_PLAYABLE` for a listing that has no songs.
pub async fn lyra_query(url: &str, limit: u64) -> Result<SpotifyQuery, CrackedError> {
    let plain = |query| SpotifyQuery {
        query,
        shortfall: None,
        cap: None,
    };
    match resolve_lyra(url, limit).await? {
        LyraResolution::Song(song) => {
            tracing::info!("{}: song", "lyra".blue());
            Ok(plain(QueryType::Song(song)))
        },
        LyraResolution::Listing(songs) => {
            tracing::info!("{}: listing of {} song(s)", "lyra".blue(), songs.len());
            if songs.is_empty() {
                return Err(CrackedError::Other(LYRA_NOTHING_PLAYABLE));
            }
            Ok(plain(songs_query(songs)))
        },
        LyraResolution::Spotify(spotify) => {
            tracing::info!("{}: listing from Spotify", "lyra".blue());
            spotify_query(&spotify, limit).await
        },
    }
}

/// A listing that came back short of what Spotify said it held.
///
/// Only constructed when there is something to report: a whole listing, or one
/// whose page declared no total, produces `None` rather than a zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListingShortfall {
    /// Items sleevenote saw, playable or not.
    pub seen: u64,
    /// Items Spotify declared the listing held.
    pub declared: u32,
    /// Declared items sleevenote never saw. Always non-zero.
    pub missing: u64,
}

impl ListingShortfall {
    /// The shortfall worth telling a user about, if any.
    #[must_use]
    pub fn of(resolution: &sleevenote::SpotifyResolution) -> Option<Self> {
        match (resolution.shortfall(), resolution.declared) {
            (Some(missing), Some(declared)) if missing > 0 => Some(Self {
                seen: resolution.items_seen,
                declared,
                missing,
            }),
            _ => None,
        }
    }
}

/// A query built from a URL, with whatever the resolution wants said about it.
#[derive(Debug)]
pub struct ResolvedQuery {
    /// The query the queueing path will run.
    pub query: NewQueryType,
    /// Set only when a Spotify listing came back short. See [`ListingShortfall`].
    pub shortfall: Option<ListingShortfall>,
    /// Set only when a Spotify listing was cut to `playlist_limit`. See [`ListingCap`].
    pub cap: Option<ListingCap>,
}

/// The order a list goes into the queue in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListOrder {
    AsListed,
    Reversed,
    Shuffled,
}

impl ListOrder {
    /// Put `songs` in this order.
    pub fn apply<T>(self, songs: &mut [T]) {
        match self {
            Self::AsListed => {},
            Self::Reversed => songs.reverse(),
            Self::Shuffled => songs.shuffle(&mut rand::rng()),
        }
    }
}

/// Wrap `input` in the proxy fallback when the top search result has a concrete URL.
/// No-op when no proxy provider is configured or no `source_url` is available.
fn wrap_with_top_source_url(input: SongbirdInput, metas: &[NewAuxMetadata]) -> SongbirdInput {
    match metas.first().and_then(|m| m.0.source_url.clone()) {
        Some(url) => with_proxy_fallback(input, url),
        None => input,
    }
}

/// What to play for an input already resolved from `metas`: the top hit's
/// link when it has one, else the search text, with the input riding along as
/// the warm input.
fn warmed_source(input: SongbirdInput, metas: &[NewAuxMetadata], search_text: &str) -> PlaySource {
    let link = match metas.first().and_then(|m| m.0.source_url.clone()) {
        Some(url) => PlayLink::Url(url),
        None => PlayLink::Search(search_text.to_owned()),
    };
    PlaySource::warmed(link, warm_input(input))
}

/// [`wrap_with_top_source_url`] on a source's warm input.
fn wrap_source_with_top_url(source: PlaySource, metas: &[NewAuxMetadata]) -> PlaySource {
    let PlaySource { link, warm } = source;
    let warm = warm.map(|warm| match warm.take::<SongbirdInput>() {
        Ok(input) => warm_input(wrap_with_top_source_url(input, metas)),
        Err(other) => other,
    });
    PlaySource { link, warm }
}

#[cfg(test)]
mod list_order_tests {
    use super::ListOrder;

    fn ordered(order: ListOrder) -> Vec<u32> {
        let mut songs: Vec<u32> = (0..100).collect();
        order.apply(&mut songs);
        songs
    }

    #[test]
    fn a_list_keeps_its_order_unless_asked() {
        assert_eq!(ordered(ListOrder::AsListed), (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn a_reversed_list_starts_with_its_last_song() {
        assert_eq!(
            ordered(ListOrder::Reversed),
            (0..100).rev().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_shuffled_list_has_the_same_songs_in_another_order() {
        let mut songs = ordered(ListOrder::Shuffled);
        // One chance in 100! of a false failure.
        assert_ne!(songs, (0..100).collect::<Vec<_>>());
        songs.sort_unstable();
        assert_eq!(songs, (0..100).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod listing_cap_tests {
    use super::ListingCap;

    #[test]
    fn a_listing_within_the_limit_is_left_whole_and_says_nothing() {
        let mut songs = vec!["a", "b", "c"];
        assert_eq!(ListingCap::apply(&mut songs, 3), None);
        assert_eq!(ListingCap::apply(&mut songs, 300), None);
        assert_eq!(songs, ["a", "b", "c"]);
    }

    #[test]
    fn a_longer_listing_keeps_its_first_songs_in_order_and_says_how_many() {
        let mut songs: Vec<u32> = (1..=1000).collect();
        let cap = ListingCap::apply(&mut songs, 300);
        assert_eq!(
            cap,
            Some(ListingCap {
                kept: 300,
                total: 1000
            })
        );
        assert_eq!(songs.len(), 300);
        assert_eq!(songs.first(), Some(&1));
        assert_eq!(songs.last(), Some(&300));
    }

    #[test]
    fn a_zero_limit_still_keeps_one_song() {
        let mut songs = vec!["a", "b"];
        assert_eq!(
            ListingCap::apply(&mut songs, 0),
            Some(ListingCap { kept: 1, total: 2 })
        );
        assert_eq!(songs, ["a"]);
    }
}
