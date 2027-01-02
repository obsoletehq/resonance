//! Keeps GPUI's process-wide asset cache bounded using a two-tier LRU:
//! small thumbnails (sidebar, track rows) stay protected from eviction by large banners/heroes,
//! and nothing is evicted by wall-clock idle time because retained GPUI views that sit visibly on
//! screen (like the sidebar) do not re-render unless invalidated.
//!
//! The cache is thread-local and must only be used from the UI thread, where GPUI renders.

use std::{
    any::TypeId,
    cell::RefCell,
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, Instant},
};

use gpui::{App, Asset, RenderImage};

/// Total decoded pixel bytes allowed across all cached images.
const BUDGET: usize = 160 * 1024 * 1024;
/// Images at or below this size (~256x256 RGBA) are treated as thumbnails and evicted only after
/// larger banners/heroes are cleared (or when thumbnails alone exceed `THUMB_BUDGET`).
const THUMB_MAX_BYTES: usize = 256 * 1024;
const THUMB_BUDGET: usize = 32 * 1024 * 1024;
/// Images drawn more recently than this are kept even past `BUDGET` to prevent same-frame thrash.
const ACTIVE_GRACE: Duration = Duration::from_secs(2);
/// How often an already-cached image refreshes its position in its LRU queue.
const TOUCH_INTERVAL: Duration = Duration::from_millis(250);

type Evict = Box<dyn FnOnce(&mut App)>;

struct Entry {
    size: usize,
    is_thumb: bool,
    stamp: u64,
    last_used: Instant,
    last_pushed: Instant,
    evict: Evict,
}

struct Cache {
    entries: HashMap<u64, Entry>,
    large_order: VecDeque<(u64, u64)>,
    thumb_order: VecDeque<(u64, u64)>,
    large_bytes: usize,
    thumb_bytes: usize,
    next_stamp: u64,
}

impl Cache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            large_order: VecDeque::new(),
            thumb_order: VecDeque::new(),
            large_bytes: 0,
            thumb_bytes: 0,
            next_stamp: 0,
        }
    }

    fn total_bytes(&self) -> usize {
        self.large_bytes.saturating_add(self.thumb_bytes)
    }

    fn take_stamp(&mut self) -> u64 {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        self.next_stamp
    }

    fn push_order(&mut self, id: u64, stamp: u64, is_thumb: bool) {
        if is_thumb {
            self.thumb_order.push_back((id, stamp));
        } else {
            self.large_order.push_back((id, stamp));
        }
    }

    fn add_bytes(&mut self, bytes: usize, is_thumb: bool) {
        if is_thumb {
            self.thumb_bytes = self.thumb_bytes.saturating_add(bytes);
        } else {
            self.large_bytes = self.large_bytes.saturating_add(bytes);
        }
    }

    fn sub_bytes(&mut self, bytes: usize, is_thumb: bool) {
        if is_thumb {
            self.thumb_bytes = self.thumb_bytes.saturating_sub(bytes);
        } else {
            self.large_bytes = self.large_bytes.saturating_sub(bytes);
        }
    }

    fn touch(&mut self, id: u64, bytes: usize, now: Instant, make_evict: impl FnOnce() -> Evict) {
        let is_thumb = bytes <= THUMB_MAX_BYTES;
        if let Some(entry) = self.entries.get_mut(&id) {
            let old_size = entry.size;
            let old_thumb = entry.is_thumb;
            let tier_changed = old_thumb != is_thumb;
            entry.size = bytes;
            entry.is_thumb = is_thumb;
            let push = tier_changed || now.saturating_duration_since(entry.last_pushed) >= TOUCH_INTERVAL;
            entry.last_used = now;
            let stamp = if push {
                self.next_stamp = self.next_stamp.wrapping_add(1);
                entry.stamp = self.next_stamp;
                entry.last_pushed = now;
                Some(self.next_stamp)
            } else {
                None
            };
            self.sub_bytes(old_size, old_thumb);
            self.add_bytes(bytes, is_thumb);
            if let Some(stamp) = stamp {
                self.push_order(id, stamp, is_thumb);
            }
            return;
        }
        let stamp = self.take_stamp();
        self.add_bytes(bytes, is_thumb);
        self.entries.insert(
            id,
            Entry {
                size: bytes,
                is_thumb,
                stamp,
                last_used: now,
                last_pushed: now,
                evict: make_evict(),
            },
        );
        self.push_order(id, stamp, is_thumb);
    }

    fn peek_valid_front(&mut self, is_thumb: bool) -> Option<(u64, u64, Instant)> {
        let queue = if is_thumb {
            &mut self.thumb_order
        } else {
            &mut self.large_order
        };
        while let Some((id, stamp)) = queue.front().copied() {
            match self.entries.get(&id) {
                Some(entry) if entry.stamp == stamp && entry.is_thumb == is_thumb => {
                    return Some((id, stamp, entry.last_used));
                }
                _ => {
                    queue.pop_front();
                }
            }
        }
        None
    }

    fn pop_front(&mut self, is_thumb: bool, expired: &mut Vec<Evict>) -> bool {
        let Some((id, stamp, _)) = self.peek_valid_front(is_thumb) else {
            return false;
        };
        let queue = if is_thumb {
            &mut self.thumb_order
        } else {
            &mut self.large_order
        };
        queue.pop_front();
        if let Some(entry) = self.entries.get(&id)
            && entry.stamp == stamp
            && entry.is_thumb == is_thumb
            && let Some(entry) = self.entries.remove(&id)
        {
            self.sub_bytes(entry.size, entry.is_thumb);
            expired.push(entry.evict);
            return true;
        }
        false
    }

    /// Evicts oldest non-active entries from one tier while `over` holds.
    fn evict_tier(
        &mut self,
        is_thumb: bool,
        now: Instant,
        respect_grace: bool,
        expired: &mut Vec<Evict>,
        over: impl Fn(&Self) -> bool,
    ) {
        while over(self) && self.entries.len() > usize::from(respect_grace) {
            let Some((_, _, last_used)) = self.peek_valid_front(is_thumb) else {
                break;
            };
            if respect_grace && now.saturating_duration_since(last_used) < ACTIVE_GRACE {
                break;
            }
            if !self.pop_front(is_thumb, expired) {
                break;
            }
        }
    }

    fn trim_to(&mut self, limit: usize) -> Vec<Evict> {
        let mut expired = Vec::new();
        let now = Instant::now();
        // Shed large banners/heroes first so sidebar and row thumbnails stay warm on reopen.
        self.evict_tier(false, now, false, &mut expired, |c| {
            c.total_bytes() > limit || (limit == 0 && !c.entries.is_empty())
        });
        self.evict_tier(true, now, false, &mut expired, |c| {
            c.total_bytes() > limit || (limit == 0 && !c.entries.is_empty())
        });
        expired
    }

    fn track(
        &mut self,
        id: u64,
        bytes: usize,
        now: Instant,
        make_evict: impl FnOnce() -> Evict,
    ) -> Vec<Evict> {
        self.touch(id, bytes, now, make_evict);
        let mut expired = Vec::new();
        if self.thumb_bytes > THUMB_BUDGET {
            self.evict_tier(true, now, true, &mut expired, |c| c.thumb_bytes > THUMB_BUDGET);
        }
        if self.total_bytes() > BUDGET {
            self.evict_tier(false, now, true, &mut expired, |c| c.total_bytes() > BUDGET);
        }
        if self.total_bytes() > BUDGET {
            self.evict_tier(true, now, true, &mut expired, |c| c.total_bytes() > BUDGET);
        }
        expired
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::new());
}

fn defer_evict(expired: Vec<Evict>, cx: &mut App) {
    if !expired.is_empty() {
        cx.defer(move |cx| {
            for evict in expired {
                evict(cx);
            }
        });
    }
}

/// An id of an asset key, unique across the asset types.
pub fn asset_id<A: Asset>(key: &A::Source) -> u64 {
    let mut hasher = DefaultHasher::new();
    TypeId::of::<A>().hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

/// Pixel bytes an image occupies in memory across all frames.
pub fn image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|index| image.as_bytes(index))
        .map(<[u8]>::len)
        .sum()
}

/// Records a picture that is about to be drawn and evicts oldest large entries past `BUDGET`
/// without dropping images drawn within `ACTIVE_GRACE` or evicting static visible thumbnails.
pub fn track(
    id: u64,
    bytes: usize,
    make_evict: impl FnOnce() -> Evict + 'static,
    cx: &mut App,
) {
    let now = Instant::now();
    let expired = CACHE.with(|cache| cache.borrow_mut().track(id, bytes, now, make_evict));
    defer_evict(expired, cx);
}

/// Evicts large images first, then thumbnails, until total cached bytes are at or below `limit`.
pub fn trim_to(limit: usize, cx: &mut App) {
    let expired = CACHE.with(|cache| cache.borrow_mut().trim_to(limit));
    defer_evict(expired, cx);
}

/// Hints the system allocator to return freed heap pages to the OS.
pub fn release_unused_memory() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: passing null targets all malloc zones and goal 0 releases what is reclaimable.
        unsafe {
            malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_to_sheds_large_images_before_thumbnails() {
        let mut cache = Cache::new();
        let now = Instant::now();
        let thumb_size = 64 * 1024;
        let large_size = 4 * 1024 * 1024;
        cache.touch(1, thumb_size, now, || Box::new(|_| {}));
        cache.touch(2, large_size, now + Duration::from_millis(10), || Box::new(|_| {}));

        let evicted = cache.trim_to(thumb_size);
        assert_eq!(evicted.len(), 1);
        assert!(cache.entries.contains_key(&1), "thumbnail should stay warm");
        assert!(!cache.entries.contains_key(&2), "large image should be evicted first");
        assert_eq!(cache.total_bytes(), thumb_size);

        let evicted = cache.trim_to(0);
        assert_eq!(evicted.len(), 1);
        assert_eq!(cache.total_bytes(), 0);
        assert!(cache.entries.is_empty());

        cache.touch(99, 0, now, || Box::new(|_| {}));
        let evicted = cache.trim_to(0);
        assert_eq!(evicted.len(), 1);
        assert!(cache.entries.is_empty());
    }

    #[test]
    fn static_visible_thumbnails_survive_long_idle_and_large_browsing() {
        let mut cache = Cache::new();
        let t0 = Instant::now();
        // Sidebar thumbnail rendered once and never re-rendered for 10 minutes.
        cache.track(1, 64 * 1024, t0, || Box::new(|_| {}));

        let mut now = t0 + Duration::from_secs(600);
        let banner_size = 20 * 1024 * 1024;
        let mut evicted = Vec::new();
        for id in 10..20 {
            now += ACTIVE_GRACE + Duration::from_secs(1);
            evicted.extend(cache.track(id, banner_size, now, || Box::new(|_| {})));
        }
        assert!(!evicted.is_empty(), "old banners should evict to stay within BUDGET");
        assert!(
            cache.entries.contains_key(&1),
            "static sidebar thumbnail must not be evicted by idle time or banner churn"
        );
        assert!(cache.total_bytes() <= BUDGET);
    }

    #[test]
    fn active_grace_prevents_same_frame_eviction_past_budget() {
        let mut cache = Cache::new();
        let t0 = Instant::now();
        let half_plus = (BUDGET / 2) + 1;
        let evicted1 = cache.track(1, half_plus, t0, || Box::new(|_| {}));
        let evicted2 = cache.track(2, half_plus, t0, || Box::new(|_| {}));
        assert!(evicted1.is_empty());
        assert!(evicted2.is_empty());
        assert!(cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&2));

        let later = t0 + ACTIVE_GRACE + Duration::from_millis(1);
        let evicted3 = cache.track(2, half_plus, later, || Box::new(|_| {}));
        assert_eq!(evicted3.len(), 1);
        assert!(!cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&2));
    }

    #[test]
    fn rapidly_redrawn_entry_does_not_block_budget_eviction() {
        let mut cache = Cache::new();
        let t0 = Instant::now();
        let half = (BUDGET / 2) + 1;
        cache.track(1, half, t0, || Box::new(|_| {}));
        let mut now = t0;
        let mut evicted = Vec::new();
        while now.saturating_duration_since(t0) <= ACTIVE_GRACE + Duration::from_secs(1) {
            now += Duration::from_millis(16);
            evicted.extend(cache.track(1, half, now, || Box::new(|_| {})));
            if now.saturating_duration_since(t0) == Duration::from_millis(16) {
                cache.track(2, half, now, || Box::new(|_| {}));
            }
        }
        // Push a third large entry; entry 2 (older than ACTIVE_GRACE) must be evicted past entry 1.
        evicted.extend(cache.track(3, half, now, || Box::new(|_| {})));
        assert_eq!(evicted.len(), 1);
        assert!(!cache.entries.contains_key(&2));
        assert!(cache.entries.contains_key(&1));
        assert!(cache.entries.contains_key(&3));
    }
}
