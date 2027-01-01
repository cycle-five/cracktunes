//! A file someone uploaded, played straight from its link.
//!
//! An MP4's index (`moov`) is usually at its end, and nothing plays without it.
//! songbird's `HttpRequest` cannot seek, so it never gets there, and the track
//! failed with `isomp4: missing moov atom`. An MP4 is therefore fetched whole,
//! up to [`MAX_HELD`], and played from memory. Everything else is streamed.
use super::retry::REFUSED;
use async_trait::async_trait;
use futures::TryStreamExt;
use songbird::input::{AudioStream, AudioStreamError, Compose, HttpRequest, Input};
use std::io::Cursor;
use symphonia::core::io::MediaSource;
use url::Url;

/// The largest MP4 held in memory. A larger one is streamed, and plays if its
/// index is at the front.
const MAX_HELD: usize = 64 * 1024 * 1024;

/// The extensions of files in the MP4 family.
const MP4: [&str; 6] = ["mp4", "m4a", "m4b", "m4v", "mov", "3gp"];

/// The uploaded file at `url`, opened when it is its turn.
#[must_use]
pub fn upload(client: reqwest::Client, url: String) -> Input {
    let http = HttpRequest::new(client, url);
    if is_mp4(&http.request) {
        Input::Lazy(Box::new(HeldMp4 {
            http,
            max: MAX_HELD,
        }))
    } else {
        http.into()
    }
}

/// Whether the link's file name ends like an MP4's.
fn is_mp4(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some((_, extension)) = url.path().rsplit_once('.') else {
        return false;
    };
    MP4.iter().any(|mp4| extension.eq_ignore_ascii_case(mp4))
}

/// An MP4 that is fetched whole before it plays.
struct HeldMp4 {
    http: HttpRequest,
    max: usize,
}

impl HeldMp4 {
    /// The file, or `None` when it is larger than `max`.
    async fn fetch(&self) -> Result<Option<Vec<u8>>, AudioStreamError> {
        let failed = |why: reqwest::Error| AudioStreamError::Fail(why.into());
        let response = self.http.client.get(&self.http.request).send().await;
        let response = response.map_err(failed)?;
        if !response.status().is_success() {
            let why = format!("{REFUSED} {}", response.status());
            return Err(AudioStreamError::Fail(why.into()));
        }
        let mut held = Vec::new();
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.try_next().await.map_err(failed)? {
            if held.len() + chunk.len() > self.max {
                return Ok(None);
            }
            held.extend_from_slice(&chunk);
        }
        Ok(Some(held))
    }
}

#[async_trait]
impl Compose for HeldMp4 {
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        Err(AudioStreamError::Unsupported)
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        match self.fetch().await? {
            Some(held) => Ok(AudioStream {
                input: Box::new(Cursor::new(held)),
            }),
            None => self.http.create_async().await,
        }
    }

    fn should_create_async(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use songbird::input::codecs::{get_codec_registry, get_probe};
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    /// Two seconds of AAC and video, with the index after them, as most
    /// programs write it.
    const INDEX_AT_END: &[u8] = include_bytes!("../../test_data/index-at-end.mp4");

    /// Serve `status` and [`INDEX_AT_END`] to every request.
    fn serve(status: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let _ = socket.read(&mut [0; 4096]);
                let len = INDEX_AT_END.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(INDEX_AT_END);
            }
        });
        format!("http://{address}/a/My%20Song.MP4?ex=1&hm=a.b")
    }

    async fn plays(input: Input) -> Result<(), String> {
        let ready = input.make_playable_async(get_codec_registry(), get_probe());
        ready.await.map(drop).map_err(|why| why.to_string())
    }

    #[tokio::test]
    async fn an_mp4_with_its_index_at_the_end_plays() {
        let url = serve("200 OK");
        plays(upload(reqwest::Client::new(), url)).await.unwrap();
    }

    /// Why [`HeldMp4`] exists. When this fails, songbird can do it alone.
    #[tokio::test]
    async fn songbird_alone_cannot_play_it() {
        let http = HttpRequest::new(reqwest::Client::new(), serve("200 OK"));
        let why = plays(http.into()).await.unwrap_err();
        assert!(why.contains("moov"), "{why}");
    }

    #[tokio::test]
    async fn a_larger_one_is_not_held() {
        let http = HttpRequest::new(reqwest::Client::new(), serve("200 OK"));
        for (max, held) in [(INDEX_AT_END.len(), true), (INDEX_AT_END.len() - 1, false)] {
            let http = http.clone();
            let file = HeldMp4 { http, max }.fetch().await.unwrap();
            assert_eq!(file.is_some(), held, "{max}");
        }
    }

    /// The refused-stream retry goes by this text.
    #[tokio::test]
    async fn a_refusal_reads_like_songbirds() {
        let url = serve("403 Forbidden");
        let Input::Lazy(mut file) = upload(reqwest::Client::new(), url) else {
            panic!("an upload is opened when it is its turn");
        };
        let why = file.create_async().await.err().unwrap().to_string();
        assert!(why.contains(REFUSED), "{why}");
    }

    #[test]
    fn only_the_mp4_family_is_held() {
        for link in [
            "https://a.b/x.mp4?ex=1",
            "https://a.b/x.M4A",
            "https://a.b/y/x.mov",
        ] {
            assert!(is_mp4(link), "{link}");
        }
        for link in [
            "https://a.b/x.mp3",
            "https://a.b/x?f=x.mp4",
            "https://a.b/mp4",
            "--evil",
        ] {
            assert!(!is_mp4(link), "{link}");
        }
    }
}
