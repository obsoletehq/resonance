use super::state::Repeat;

pub const RADIO_CONTEXT_PREFIX: &str = "radio:";
pub const WAVE_CONTEXT_PREFIX: &str = "wave:";
pub const DAILY_MIX_CONTEXT_PREFIX: &str = "playlist:daily-mix-";
pub const RADIO_REFILL_THRESHOLD: usize = 1;
pub const RADIO_QUEUE_SIZE: usize = 20;
pub const RADIO_REFILL_SIZE: usize = 20;

pub fn is_wave_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(WAVE_CONTEXT_PREFIX))
}

pub fn is_radio_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(RADIO_CONTEXT_PREFIX)) || is_wave_context(context)
}

pub fn is_daily_mix_context(context: Option<&str>) -> bool {
    context.is_some_and(|c| c.starts_with(DAILY_MIX_CONTEXT_PREFIX))
}

pub fn next_repeat_mode(current: Repeat, radio: bool) -> Repeat {
    match current {
        Repeat::Off if radio => Repeat::One,
        Repeat::Off => Repeat::All,
        Repeat::All if !radio => Repeat::One,
        _ => Repeat::Off,
    }
}

pub fn similar_batch_size(queue_len: usize) -> usize {
    if queue_len <= 1 {
        RADIO_QUEUE_SIZE - 1
    } else {
        RADIO_REFILL_SIZE
    }
}

pub fn should_refill_radio(queue_len: usize, current: usize) -> bool {
    queue_len.saturating_sub(current + 1) <= RADIO_REFILL_THRESHOLD
}
