//! Who songs are added as, and what they are once in a server's list.
//!
//! Every function that adds songs takes a [`Turn`], and only a named door
//! hands one out: [`adding`](crate::music::door::adding) for people, and here
//! [`Turn::bought`], [`Turn::house`] and [`Turn::resumed`].
//! The block added is the turn's owner's, and each entry takes the turn's
//! standing. A person's turn, their own or bought, makes them each entry's
//! requester; on the others an entry keeps the requester it came with.
//!
//! A turn cannot be copied, so the one a person adds on ends with the add:
//!
//! ```compile_fail,E0277
//! fn keepable<T: Clone>() {}
//! keepable::<crack_music::music::turn::Turn>();
//! ```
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
#[derive(Debug)]
pub struct Turn {
    owner: Requester,
    standing: Standing,
    /// Every entry added on the turn is `owner`'s, whatever its track says, so
    /// that they can always take it with them.
    claims: bool,
}

impl Turn {
    /// `user` adding songs of their own. People get this from
    /// [`adding`](crate::music::door::adding); a load, which already holds
    /// their shelf, makes it here.
    pub(crate) fn own(user: UserId) -> Self {
        Self {
            owner: Requester::User(user),
            standing: Standing::Own,
            claims: true,
        }
    }

    /// The shop: `by` paid for the songs, in this room.
    #[must_use]
    pub fn bought(by: UserId) -> Self {
        Self {
            owner: Requester::User(by),
            standing: Standing::Bought,
            claims: true,
        }
    }

    /// Autoplay and games: the songs are nobody's.
    #[must_use]
    pub fn house() -> Self {
        Self {
            owner: Requester::Auto,
            standing: Standing::House,
            claims: false,
        }
    }

    /// A saved queue going back as it was.
    #[must_use]
    pub fn resumed(owner: Requester, standing: Standing) -> Self {
        Self {
            owner,
            standing,
            claims: false,
        }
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

    /// Make `entry` the turn's: on a person's turn its owner's, of the turn's
    /// standing. On the others `Own` changes no standing: a new entry is
    /// already its requester's, or the house's when it is autoplay's, and a
    /// stored row with no standing reads as `Own`.
    pub(crate) fn stamp(&self, entry: &mut QueueEntry) {
        if self.claims {
            entry.requester = Some(self.owner);
        }
        // A track that came as nobody's is the house's, which a person's turn
        // undoes: its owner must be able to take it with them.
        if self.claims || self.standing != Standing::Own {
            entry.standing = self.standing;
        }
    }
}
