//! Joins a voice channel on the local Microcord and writes down what it hears:
//! `smoke-ear <guild> <channel> <out.s16>`, with its token in `EAR_TOKEN`.
//!
//! Stereo, 48 kHz, 16 bits. Silence is written as silence, so a place in the
//! file is a time: the first tick's, in Unix milliseconds, is printed.

use serenity::{
    async_trait,
    gateway::client::ClientBuilder,
    http::HttpBuilder,
    model::id::{ChannelId, GuildId},
    prelude::*,
    secrets::Token,
};
use songbird::{
    driver::{DecodeConfig, DecodeMode},
    Config, CoreEvent, Event, EventContext, Songbird,
};
use std::{
    fs::File,
    io::{BufWriter, Write},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 20 ms of stereo sound.
const TICK: usize = 1920;

struct Nothing;
impl serenity::gateway::client::EventHandler for Nothing {}

struct Ear(Mutex<(BufWriter<File>, bool)>);

#[async_trait]
impl songbird::EventHandler for Ear {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let EventContext::VoiceTick(tick) = ctx else {
            return None;
        };
        let mut heard = [0i16; TICK];
        for pcm in tick.speaking.values().filter_map(|data| data.decoded_voice.as_ref()) {
            for (sum, sample) in heard.iter_mut().zip(pcm) {
                *sum = sum.saturating_add(*sample);
            }
        }
        let bytes: Vec<u8> = heard.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        let mut out = self.0.lock().unwrap();
        if !out.1 {
            out.1 = true;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            println!("{}", now.as_millis());
        }
        out.0.write_all(&bytes).unwrap();
        out.0.flush().unwrap();
        None
    }
}

#[tokio::main]
async fn main() {
    #[allow(deprecated)] // plain TLS to this machine is all it is for
    rustls::crypto::ring::default_provider().install_default().unwrap();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let guild = GuildId::new(args[0].parse().unwrap());
    let channel = ChannelId::new(args[1].parse().unwrap());
    let out = BufWriter::new(File::create(&args[2]).unwrap());
    let token: Token = std::env::var("EAR_TOKEN").unwrap().parse().unwrap();

    let http = HttpBuilder::new(token.clone())
        .proxy("http://127.0.0.1:8080")
        .ratelimiter_disabled(true)
        .build();
    let decode = DecodeMode::Decode(DecodeConfig::default());
    let songbird = Songbird::serenity_from_config(Config::default().decode_mode(decode));
    let mut client =
        ClientBuilder::new_with_http(token, Arc::new(http), GatewayIntents::non_privileged())
            .voice_manager(Arc::clone(&songbird) as _)
            .event_handler(Arc::new(Nothing))
            .await
            .unwrap();
    tokio::spawn(async move { client.start().await.unwrap() });
    tokio::time::sleep(Duration::from_secs(3)).await;
    songbird
        .get_or_insert(guild)
        .lock()
        .await
        .add_global_event(CoreEvent::VoiceTick.into(), Ear(Mutex::new((out, false))));
    let _call = songbird.join(guild, channel).await.unwrap();
    std::future::pending::<()>().await;
}
