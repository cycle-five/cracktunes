//! Who songs are added as, and what they are once in a server's list.
//!
//! Every function that adds songs takes a [`Turn`], and only a named door
//! hands one out: [`Slots::enter`](crate::music::shelf::Slots::enter) for
//! people, and here [`Turn::bought`], [`Turn::house`] and [`Turn::resumed`].
//! The block added is the turn's owner's; each entry keeps the requester it
//! came with and takes the turn's standing.
//!
//! A turn cannot be built by hand. The doors work from outside the crate:
//!
//! ```
//! use crack_music::music::{
//!     turn::Turn,
//!     view::{Requester, Standing},
//! };
//! let turn = Turn::house();
//! assert_eq!((turn.owner(), turn.standing()), (Requester::Auto, Standing::House));
//! ```
//!
//! and nothing else does:
//!
//! ```compile_fail,E0451
//! use crack_music::music::{
//!     turn::Turn,
//!     view::{Requester, Standing},
//! };
//! let turn = Turn {
//!     owner: Requester::Auto,
//!     standing: Standing::House,
//! };
//! ```

use crate::music::view::{QueueEntry, Requester, Standing};
use serenity::all::UserId;

/// The right to add songs to a server, as someone.
#[derive(Debug, Clone, Copy)]
pub struct Turn {
    owner: Requester,
    standing: Standing,
}

impl Turn {
    /// `user` adding songs of their own. People get this from
    /// [`Slots::enter`](crate::music::shelf::Slots::enter); a load, which
    /// already holds their shelf, makes it here.
    pub(crate) fn own(user: UserId) -> Self {
        Self {
            owner: Requester::User(user),
            standing: Standing::Own,
        }
    }

    /// The shop: `by` paid for the songs, in this room.
    #[must_use]
    pub fn bought(by: UserId) -> Self {
        Self {
            owner: Requester::User(by),
            standing: Standing::Bought,
        }
    }

    /// Autoplay and games: the songs are nobody's.
    #[must_use]
    pub fn house() -> Self {
        Self {
            owner: Requester::Auto,
            standing: Standing::House,
        }
    }

    /// A saved queue going back as it was.
    #[must_use]
    pub fn resumed(owner: Requester, standing: Standing) -> Self {
        Self { owner, standing }
    }

    /// Whose block the songs go in.
    #[must_use]
    pub fn owner(&self) -> Requester {
        self.owner
    }

    #[must_use]
    pub fn standing(&self) -> Standing {
        self.standing
    }

    /// Give `entry` the turn's standing. `Own` changes nothing: a new entry is
    /// already its requester's, or the house's when it is autoplay's, and a
    /// stored row with no standing reads as `Own`.
    pub(crate) fn stamp(&self, entry: &mut QueueEntry) {
        if self.standing != Standing::Own {
            entry.standing = self.standing;
        }
    }
}
