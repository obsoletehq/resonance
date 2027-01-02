mod modal;
mod parts;

pub use modal::FriendsModal;
pub use parts::{FriendsShell, PersonList, SendRow};
pub(crate) use parts::{card_surface, matches_query};
