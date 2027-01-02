pub mod artist;
pub mod audio_variant;
pub mod card;
pub mod collection;
pub mod monthly_listeners;
pub mod plays;
pub mod queue;
pub mod search;
pub mod shelf;
pub mod text;
pub mod thumbnail;
pub mod track;

use regex::Regex;

pub(crate) fn pattern(source: &str) -> Option<Regex> {
    Regex::new(source).ok()
}

#[cfg(test)]
pub(crate) mod tests;
