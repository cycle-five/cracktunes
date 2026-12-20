use crate::messaging::discord::ToDiscord;
use crate::{
    commands::cmd_check_music,
    errors::CrackedError,
    handlers::track_end::ModifyQueueHandler,
    messaging::{
        courier,
        interface::{create_queue_btns, create_queue_embed},
        message::CrackedMessage,
        messages::QUEUE_EXPIRED,
        queue_summary::create_collapsed_queue_embed,
        render::Rendered,
        transport::DiscordTransport,
    },
    utils::{calculate_num_pages, forget_queue_message},
    Context, Data, Error,
};
use ::serenity::builder::CreateInteractionResponse;
use ::serenity::futures::StreamExt;
use crack_guild::cache::QueueMessageState;
use crack_model::Card;
use crack_music::music::view::QueueEntry;
use crack_types::QueueForm;
use serenity::all::GuildId;
use std::{cmp::min, sync::Arc, time::Duration};
use tokio::sync::RwLock;

const EMBED_TIMEOUT: u64 = 3600;

/// What an expired queue message is edited to say.
fn expired_card() -> Card {
    Card {
        description: Some(QUEUE_EXPIRED.to_string()),
        ..Card::default()
    }
}

/// The state a new queue message starts in: page one, in the form the server
/// chose (else the bot's default).
pub(crate) async fn initial_state(data: &Data, guild: GuildId) -> QueueMessageState {
    QueueMessageState {
        page: 0,
        form: crate::music::effective_queue_form(data, guild).await,
    }
}

/// What a button does to a message's state; `None` for an id that is not one
/// of the queue message's. Paging changes the page only, the toggle the form
/// only, so expanding returns to the page the message was on.
pub(crate) fn pressed(
    state: QueueMessageState,
    id: &str,
    num_pages: usize,
) -> Option<QueueMessageState> {
    let last = num_pages.saturating_sub(1);
    // The queue may have shrunk under the stored page: start from what the
    // reader was shown.
    let state = QueueMessageState {
        page: min(state.page, last),
        ..state
    };
    let page = match id {
        "<<" => 0,
        "<" => min(state.page.saturating_sub(1), last),
        ">" => min(state.page.saturating_add(1), last),
        ">>" => last,
        "collapse" => {
            return Some(QueueMessageState {
                form: QueueForm::Collapsed,
                ..state
            })
        },
        "expand" => {
            return Some(QueueMessageState {
                form: QueueForm::Full,
                ..state
            })
        },
        _ => return None,
    };
    Some(QueueMessageState { page, ..state })
}

/// A queue message as `state` says it should look, and that state with the
/// page clamped to the queue as it is now. The one place `/queue` and the
/// redraw both render from, so they cannot drift. Reads the guild's blocks and
/// the playback position only for the collapsed form, and holds no lock.
pub(crate) async fn render_queue_message(
    data: &Data,
    guild: GuildId,
    entries: &[QueueEntry],
    state: QueueMessageState,
) -> (Rendered, QueueMessageState) {
    let num_pages = calculate_num_pages(entries);
    let state = QueueMessageState {
        page: min(state.page, num_pages - 1),
        ..state
    };
    let card = match state.form {
        QueueForm::Full => create_queue_embed(entries, state.page).await,
        QueueForm::Collapsed => {
            let queue = data.queue(guild);
            // The position of the snapshot's current track, not of whichever
            // track is current by now.
            let position = match entries.first() {
                Some(current) => queue.playback_of(current.id).await,
                None => None,
            }
            .map_or(Duration::ZERO, |playback| playback.position);
            create_collapsed_queue_embed(entries, &queue.blocks(), position)
        },
    };
    (
        Rendered::card(card).with_rows(create_queue_btns(state.form, state.page, num_pages)),
        state,
    )
}

/// Store the page a render clamped to, but only if the message is still in the
/// state the render started from: a press that landed meanwhile owns the state,
/// and is drawn on the next try. The lock is not held across any await but its
/// own.
pub(crate) async fn keep_clamped_page(
    state: &RwLock<QueueMessageState>,
    drawn_from: QueueMessageState,
    drawn: QueueMessageState,
) {
    let mut guard = state.write().await;
    if *guard == drawn_from {
        guard.page = drawn.page;
    }
}

/// Display the current queue.
#[poise::command(
    category = "Music",
    check = "cmd_check_music",
    slash_command,
    prefix_command,
    aliases("list", "q"),
    guild_only
)]
pub async fn queue(
    ctx: Context<'_>,
    #[flag]
    #[description = "Show the help menu for this command."]
    help: bool,
) -> Result<(), Error> {
    if help {
        return crate::commands::help::wrapper(ctx).await;
    }
    queue_internal(ctx).await
}

use poise::serenity_prelude::CollectComponentInteractions;

/// Internal queue function.
pub async fn queue_internal(ctx: Context<'_>) -> Result<(), Error> {
    let guild_id = ctx.guild_id().ok_or(CrackedError::NoGuildId)?;
    ctx.data()
        .voices
        .of(guild_id)
        .channel()
        .await
        .ok_or(CrackedError::NotConnected)?;
    let own_queue = ctx.data().queue(guild_id);

    // FIXME
    let tracks = own_queue.entries();
    tracing::info!("tracks: {:?}", tracks.len());

    let start = initial_state(&ctx.data(), guild_id).await;
    let (first, start) = render_queue_message(&ctx.data(), guild_id, &tracks, start).await;
    let message = courier::reply_rendered(ctx, first, false)
        .await?
        .into_message()
        .await?;

    let state = Arc::new(RwLock::new(start));

    // store this interaction to context.data for later edits
    let data = ctx.data();
    data.guild_cache_map
        .lock()
        .await
        .entry(guild_id)
        .or_default()
        .queue_messages
        .push((message.clone(), state.clone()));

    // refresh the queue interaction whenever a track ends
    own_queue.add_listener(Arc::new(ModifyQueueHandler {
        http: ctx.serenity_context().http.clone(),
        cache: ctx.serenity_context().cache.clone(),
        data: data.clone(),
        guild_id,
    }));

    let mut cib = message
        .id
        .collect_component_interactions(ctx.serenity_context())
        .timeout(Duration::from_secs(EMBED_TIMEOUT))
        .stream();

    while let Some(mci) = cib.next().await {
        let btn_id = &mci.data.custom_id;

        // refetch the queue in case it changed
        let tracks = own_queue.entries();
        let num_pages = calculate_num_pages(&tracks);

        // The new state is written before the response goes out, and the
        // lock is not held across it: a redraw that lands in between reads
        // the form this press chose.
        let chosen = {
            let mut guard = state.write().await;
            let Some(next) = pressed(*guard, btn_id, num_pages) else {
                continue;
            };
            *guard = next;
            next
        };

        let (flipped, drawn) = render_queue_message(&data, guild_id, &tracks, chosen).await;
        keep_clamped_page(&state, chosen, drawn).await;
        #[expect(
            clippy::disallowed_methods,
            reason = "component responses move in PR 2"
        )]
        mci.create_response(
            ctx.http(),
            CreateInteractionResponse::UpdateMessage(flipped.to_interaction_message()),
        )
        .await?;
    }

    let transport = DiscordTransport::of(ctx.serenity_context());
    let expired = CrackedMessage::Card(Box::new(expired_card()));
    if let Err(err) =
        courier::edit_message(&transport, message.channel_id, message.id, &expired).await
    {
        tracing::warn!("could not mark the queue expired (message deleted?): {err:?}");
    }

    forget_queue_message(data, &message, guild_id)
        .await
        .map_err(Into::into)
}

#[cfg(test)]
mod pins {
    use super::*;
    use crack_guild::cache::QueueMessageState;
    use crack_model::Row;
    use crack_types::QueueForm;

    fn state(page: usize, form: QueueForm) -> QueueMessageState {
        QueueMessageState { page, form }
    }

    fn button_ids(rendered: &Rendered) -> Vec<String> {
        rendered
            .rows
            .iter()
            .flat_map(|row| match row {
                Row::Buttons(buttons) => buttons.iter().map(|b| b.id.clone()).collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    async fn data_with_queue(n: usize) -> (crate::Data, Vec<crack_music::music::view::QueueEntry>) {
        use crate::music::ops::test_support::{queue_on, GUILD};
        let data = crate::Data(Arc::new(crate::DataInner::default()));
        queue_on(&data.music_data(), n).await;
        let entries = data.queue(GUILD).entries();
        (data, entries)
    }

    #[tokio::test]
    async fn the_full_form_renders_the_page_and_five_buttons() {
        use crate::music::ops::test_support::GUILD;
        let (data, entries) = data_with_queue(25).await;
        let (rendered, kept) =
            render_queue_message(&data, GUILD, &entries, state(1, QueueForm::Full)).await;
        assert_eq!(kept, state(1, QueueForm::Full));
        assert_eq!(button_ids(&rendered), ["<<", "<", ">", ">>", "collapse"]);
        let card = &rendered.cards[0];
        assert_eq!(
            card.footer.as_ref().unwrap().text,
            create_queue_embed(&entries, 1).await.footer.unwrap().text
        );
    }

    #[tokio::test]
    async fn the_collapsed_form_renders_the_summary_and_one_button() {
        use crate::music::ops::test_support::GUILD;
        let (data, entries) = data_with_queue(25).await;
        let (rendered, kept) =
            render_queue_message(&data, GUILD, &entries, state(1, QueueForm::Collapsed)).await;
        assert_eq!(kept.form, QueueForm::Collapsed);
        assert_eq!(button_ids(&rendered), ["expand"]);
        let footer = rendered.cards[0].footer.as_ref().unwrap().text.clone();
        assert!(footer.contains("Track 1 of 25"), "{footer}");
    }

    #[tokio::test]
    async fn a_page_beyond_the_end_is_clamped_in_the_returned_state() {
        use crate::music::ops::test_support::GUILD;
        let (data, entries) = data_with_queue(25).await;
        let last = calculate_num_pages(&entries) - 1;
        let (_, kept) =
            render_queue_message(&data, GUILD, &entries, state(99, QueueForm::Full)).await;
        assert_eq!(kept, state(last, QueueForm::Full));
    }

    #[tokio::test]
    async fn a_clamped_page_is_kept_only_while_the_state_is_what_was_drawn() {
        let stored = RwLock::new(state(9, QueueForm::Full));
        keep_clamped_page(
            &stored,
            state(9, QueueForm::Full),
            state(4, QueueForm::Full),
        )
        .await;
        assert_eq!(*stored.read().await, state(4, QueueForm::Full));

        // A paging press landed while it was drawn: its page stands.
        let stored = RwLock::new(state(1, QueueForm::Full));
        keep_clamped_page(
            &stored,
            state(0, QueueForm::Full),
            state(0, QueueForm::Full),
        )
        .await;
        assert_eq!(*stored.read().await, state(1, QueueForm::Full));

        // So does a form press.
        let stored = RwLock::new(state(7, QueueForm::Collapsed));
        keep_clamped_page(
            &stored,
            state(7, QueueForm::Full),
            state(4, QueueForm::Full),
        )
        .await;
        assert_eq!(*stored.read().await, state(7, QueueForm::Collapsed));
    }

    #[test]
    fn expanding_returns_to_the_page_it_was_on() {
        let collapsed = state(2, QueueForm::Collapsed);
        assert_eq!(
            pressed(collapsed, "expand", 5),
            Some(state(2, QueueForm::Full))
        );
        assert_eq!(
            pressed(state(2, QueueForm::Full), "collapse", 5),
            Some(state(2, QueueForm::Collapsed))
        );
    }

    #[test]
    fn every_button_does_its_one_thing_and_an_unknown_one_nothing() {
        let at = state(2, QueueForm::Full);
        assert_eq!(pressed(at, "<<", 5), Some(state(0, QueueForm::Full)));
        assert_eq!(pressed(at, "<", 5), Some(state(1, QueueForm::Full)));
        assert_eq!(pressed(at, ">", 5), Some(state(3, QueueForm::Full)));
        assert_eq!(pressed(at, ">>", 5), Some(state(4, QueueForm::Full)));
        assert_eq!(
            pressed(state(4, QueueForm::Full), ">", 5),
            Some(state(4, QueueForm::Full))
        );
        assert_eq!(
            pressed(state(0, QueueForm::Full), "<", 5),
            Some(state(0, QueueForm::Full))
        );
        // The queue shrank under a button press: the page follows it, from
        // the last page the reader was shown.
        assert_eq!(
            pressed(state(7, QueueForm::Full), "<", 3),
            Some(state(1, QueueForm::Full))
        );
        assert_eq!(
            pressed(state(7, QueueForm::Full), "collapse", 3),
            Some(state(2, QueueForm::Collapsed))
        );
        assert_eq!(pressed(at, "bogus", 5), None);
    }

    #[tokio::test]
    async fn a_new_queue_message_starts_in_the_servers_form() {
        use crate::music::ops::test_support::GUILD;
        let collapsed = crate::Data(Arc::new(crate::DataInner {
            queue_form_default: QueueForm::Collapsed,
            ..crate::DataInner::default()
        }));
        assert_eq!(
            initial_state(&collapsed, GUILD).await,
            state(0, QueueForm::Collapsed)
        );
        let full = crate::Data(Arc::new(crate::DataInner::default()));
        assert_eq!(initial_state(&full, GUILD).await, state(0, QueueForm::Full));
    }
    #[test]
    fn the_expired_embed_is_byte_stable() {
        assert_eq!(
            serde_json::to_string(&crate::messaging::discord::embed(&expired_card())).unwrap(),
            r#"{"type":"rich","description":"This command has expired.\nPlease feel free to reinvoke it!"}"#
        );
    }
}
