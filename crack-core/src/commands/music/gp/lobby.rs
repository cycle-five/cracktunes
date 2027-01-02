//! `/aa start`'s lobby on Discord: its card, the clicks on it, and `/aa join`
//! and `/aa end` reaching it from outside. What a click does is decided by
//! [`GpLobby::press`].

use super::playback::gp_voice_players;
use crate::{
    errors::CrackedError,
    messaging::{
        courier,
        render::RenderCx,
        transport::{DiscordPress, DiscordTransport, Transport},
    },
    Context, CrackedResult, Data, Error,
};
use crack_gp::gp::{lobby_id_prefix, GpCard, GpLobby, LobbyPress, LOBBY_TIMEOUT_SECS};
use dashmap::mapref::entry::Entry;
use futures::StreamExt;
use serenity::all::{
    ChannelId, ComponentInteraction, ComponentInteractionCollector, ComponentInteractionDataKind,
    GenericChannelId, GuildId, MessageId, UserId,
};
use std::{sync::Arc, time::Duration};

/// Shown until the started game redraws the card, and left there if it is refused.
const STARTING: &str = "▶️ The host pressed Start.";
const CANCELLED: &str = "Cancelled. No game was started.";
const TIMED_OUT: &str = "⏳ Nobody pressed Start, so no game was started.";
const CLOSED: &str = "🎭 That game is no longer being set up.";
const ALREADY_OPEN: &str = "🎭 A game is already being set up here. `/aa join` gets you in, and `/aa end` (the host) calls it off.";

/// A lobby's entry in `gp_lobbies`, removed when this is dropped, so an error
/// or a panic cannot leave a guild with a lobby nobody can close.
struct Slot {
    data: Arc<Data>,
    guild: GuildId,
    id: u64,
}

impl Slot {
    fn claim(data: Arc<Data>, guild: GuildId, lobby: GpLobby) -> CrackedResult<Self> {
        let id = lobby.id;
        match data.gp_lobbies.entry(guild) {
            Entry::Vacant(slot) => slot.insert(lobby),
            Entry::Occupied(_) => return Err(CrackedError::Other(ALREADY_OPEN)),
        };
        Ok(Self { data, guild, id })
    }

    /// Do something with the lobby. `None` once `/aa end` has taken it.
    fn with<T>(&self, f: impl FnOnce(&mut GpLobby) -> T) -> Option<T> {
        let mut lobby = self.data.gp_lobbies.get_mut(&self.guild)?;
        (lobby.id == self.id).then(|| f(&mut lobby))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.data
            .gp_lobbies
            .remove_if(&self.guild, |_, lobby| lobby.id == self.id);
    }
}

/// Show the lobby and see it through. The settings to start with, or `None` if
/// it was cancelled, timed out or ended.
// Live-Discord glue: it needs a poise Context and people clicking.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn run(
    ctx: Context<'_>,
    guild: GuildId,
    lobby: GpLobby,
) -> Result<Option<GpLobby>, Error> {
    let serenity_ctx = ctx.serenity_context();
    let transport = DiscordTransport::of(serenity_ctx);
    let voice = lobby.voice;
    let prefix = lobby_id_prefix(lobby.id);
    let card = GpCard::Lobby(Box::new(lobby.clone()));
    let slot = match Slot::claim(ctx.data(), guild, lobby) {
        Ok(slot) => slot,
        Err(err) => {
            courier::reply_as(ctx, GpCard::Line(err.to_string()).into(), true).await?;
            return Ok(None);
        },
    };
    // One collector for the lobby's whole life, listening before the card is
    // up: a room of people pressing Join at once must not lose any of them.
    let mut clicks = Box::pin(
        ComponentInteractionCollector::new(serenity_ctx)
            .filter(move |click| click.data.custom_id.starts_with(prefix.as_str()))
            .stream(),
    );
    let reply = courier::reply_as(ctx, card.into(), false).await?;
    let message = courier::locate(ctx, &reply).await;
    slot.with(|lobby| lobby.message = message);

    let idle = Duration::from_secs(LOBBY_TIMEOUT_SECS);
    loop {
        let Ok(Some(click)) = tokio::time::timeout(idle, clicks.next()).await else {
            if slot.with(|_| ()).is_some() {
                redraw(&transport, message, GpCard::LobbyClosed(TIMED_OUT)).await;
            }
            return Ok(None);
        };
        let present = gp_voice_players(&serenity_ctx.cache, guild, voice);
        let outcome = slot.with(|lobby| {
            let (action, values) = parts(&click);
            let press = lobby.press(click.user().id, &present, action, &values);
            (press, lobby.clone())
        });
        let (card, private, done) = match outcome {
            None => (GpCard::Line(CLOSED.into()), true, Some(None)),
            Some((LobbyPress::Say(text), _)) => (GpCard::Line(text), true, None),
            Some((LobbyPress::Update, lobby)) => (GpCard::Lobby(Box::new(lobby)), false, None),
            Some((LobbyPress::Cancel, _)) => (GpCard::LobbyClosed(CANCELLED), false, Some(None)),
            Some((LobbyPress::Start, lobby)) => {
                (GpCard::LobbyClosed(STARTING), false, Some(Some(lobby)))
            },
        };
        let press = DiscordPress {
            http: ctx.http(),
            interaction: &click,
        };
        let answered = if private {
            courier::respond(&press, &card.into(), &RenderCx::now(), true).await
        } else {
            courier::update(&press, &card.into(), &RenderCx::now()).await
        };
        // The click still counted, and one lost answer is no reason to close
        // the lobby on everyone else.
        if let Err(err) = answered {
            tracing::warn!("gp: answering a lobby click in {guild}: {err}");
        }
        if let Some(result) = done {
            return Ok(result);
        }
    }
}

/// The action and the picked values of a click on the lobby's card.
fn parts(click: &ComponentInteraction) -> (&str, Vec<&str>) {
    let action = click.data.custom_id.rsplit(':').next().unwrap_or_default();
    let values = match &click.data.kind {
        ComponentInteractionDataKind::StringSelect { values } => {
            values.iter().map(|value| value.as_str()).collect()
        },
        _ => Vec::new(),
    };
    (action, values)
}

/// Replace the lobby's card. Best effort: the lobby works without it.
pub(super) async fn redraw(
    transport: &dyn Transport,
    message: Option<(GenericChannelId, MessageId)>,
    card: GpCard,
) {
    let Some((channel, id)) = message else {
        return;
    };
    if let Err(err) = courier::edit_message(transport, channel, id, &card.into()).await {
        tracing::warn!("gp: editing the lobby {id} in {channel}: {err}");
    }
}

/// `/aa join` while a game is being set up. `present` lists a voice channel's
/// non-bot members.
pub(super) async fn join(
    data: &Data,
    transport: &dyn Transport,
    guild: GuildId,
    user: UserId,
    present: impl FnOnce(ChannelId) -> Vec<UserId>,
) -> CrackedResult<()> {
    let lobby = {
        let mut lobby = data
            .gp_lobbies
            .get_mut(&guild)
            .ok_or(CrackedError::NoGameInProgress)?;
        let present = present(lobby.voice);
        lobby.join(user, &present)?;
        lobby.clone()
    };
    redraw(transport, lobby.message, GpCard::Lobby(Box::new(lobby))).await;
    Ok(())
}

/// `/aa end` while a game is being set up. `false` when none is.
pub(super) async fn end(
    data: &Data,
    transport: &dyn Transport,
    guild: GuildId,
    caller: UserId,
    is_admin: bool,
) -> CrackedResult<bool> {
    let removed = data
        .gp_lobbies
        .remove_if(&guild, |_, lobby| is_admin || lobby.host == caller);
    let Some((_, lobby)) = removed else {
        return if data.gp_lobbies.contains_key(&guild) {
            Err(CrackedError::NotGameHost)
        } else {
            Ok(false)
        };
    };
    redraw(transport, lobby.message, GpCard::LobbyClosed(CANCELLED)).await;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::test_glue::{data, A, B, G, TC};
    use super::*;
    use crate::messaging::test_support::{FakeTransport, Op};
    use crack_gp::gp::{GpReveal, LobbyMode};

    fn lobby(id: u64) -> GpLobby {
        GpLobby {
            id,
            host: A,
            voice: ChannelId::new(10),
            message: Some((TC, MessageId::new(55))),
            mode: Some(LobbyMode::WrongPrompt),
            categories: Vec::new(),
            themes: Vec::new(),
            rounds: None,
            timer_secs: None,
            clip_start: Duration::ZERO,
            clip_length: None,
            reveal: GpReveal::Round,
            round_results: true,
            joined: vec![A],
            statistic_allowed: true,
        }
    }

    #[test]
    fn a_guild_sets_up_one_game_at_a_time() {
        let data = Arc::new(data());
        let slot = Slot::claim(data.clone(), G, lobby(1)).unwrap();
        assert!(Slot::claim(data.clone(), G, lobby(2)).is_err());
        assert!(slot.with(|_| ()).is_some(), "the first is untouched");
        drop(slot);
        let slot = Slot::claim(data.clone(), G, lobby(2)).unwrap();
        // Taken by `/aa end`, and a new one opened, before this one's clicks
        // stop: neither the click nor the drop may touch the new one.
        data.gp_lobbies.remove(&G);
        let newer = Slot::claim(data.clone(), G, lobby(3)).unwrap();
        assert!(slot.with(|_| ()).is_none());
        drop(slot);
        assert!(newer.with(|_| ()).is_some());
    }

    #[tokio::test]
    async fn joining_by_command_redraws_the_card() {
        let data = data();
        let fake = FakeTransport::default();
        let err = join(&data, &fake, G, B, |_| vec![A, B]).await.unwrap_err();
        assert_eq!(err, CrackedError::NoGameInProgress);
        data.gp_lobbies.insert(G, lobby(1));
        join(&data, &fake, G, B, |_| vec![A, B]).await.unwrap();
        assert_eq!(data.gp_lobbies.get(&G).unwrap().joined, [A, B]);
        assert_eq!(fake.ops(), vec![Op::Edit(TC.get(), 55)]);
        let outside = join(&data, &fake, G, UserId::new(9), |_| vec![A, B]).await;
        assert!(outside.is_err());
    }

    #[tokio::test]
    async fn only_the_host_or_an_admin_ends_a_lobby() {
        let data = data();
        let fake = FakeTransport::default();
        assert!(!end(&data, &fake, G, A, false).await.unwrap());
        data.gp_lobbies.insert(G, lobby(1));
        assert!(end(&data, &fake, G, B, false).await.is_err());
        assert!(end(&data, &fake, G, B, true).await.unwrap());
        assert!(!data.gp_lobbies.contains_key(&G));
        assert_eq!(fake.ops(), vec![Op::Edit(TC.get(), 55)]);
    }
}
