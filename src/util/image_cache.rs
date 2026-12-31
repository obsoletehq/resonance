//! Keeps GPUI's process-wide asset cache bounded: pictures that have not been on screen lately
//! are dropped from the CPU cache and from the sprite atlas after the frame that stopped using them.
//!
//! The cache is thread-local and must only be used from the UI thread, where GPUI renders.

use std::{
    any::TypeId,
    cell::RefCell,
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
};

use gpui::{App, Asset, RenderImage};

/// How many bytes of decoded pictures the asset cache may hold.
const BUDGET: usize = 32 * 1024 * 1024;

struct Cache {
    sizes: HashMap<u64, usize>,
    order: VecDeque<u64>,
    evict: HashMap<u64, Box<dyn FnOnce(&mut App)>>,
    bytes: usize,
}

impl Cache {
    fn trim_to(&mut self, limit: usize) -> Vec<Box<dyn FnOnce(&mut App)>> {
        let mut expired: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
        while self.bytes > limit || (limit == 0 && !self.order.is_empty()) {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(size) = self.sizes.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(size);
            }
            if let Some(evict) = self.evict.remove(&oldest) {
                expired.push(evict);
            }
        }
        expired
    }
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache {
        sizes: HashMap::new(),
        order: VecDeque::new(),
        evict: HashMap::new(),
        bytes: 0,
    });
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

/// Records a picture that is about to be drawn. If the cache outgrows its budget, the least
/// recently used pictures are evicted after this frame through the closure `make_evict` returns.
pub fn track(
    id: u64,
    bytes: usize,
    make_evict: impl FnOnce() -> Box<dyn FnOnce(&mut App) + 'static>,
    cx: &mut App,
) {
    let expired = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(old) = cache.sizes.insert(id, bytes) {
            cache.bytes -= old;
            if let Some(at) = cache.order.iter().position(|key| *key == id) {
                cache.order.remove(at);
            }
        }
        cache.order.push_back(id);
        if !cache.evict.contains_key(&id) {
            cache.evict.insert(id, make_evict());
        }
        cache.bytes += bytes;

        let mut expired: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
        while cache.bytes > BUDGET && cache.order.len() > 1 {
            let Some(oldest) = cache.order.pop_front() else {
                break;
            };
            if oldest == id {
                // the picture on screen right now is always the last to go
                cache.order.push_back(oldest);
                break;
            }
            if let Some(size) = cache.sizes.remove(&oldest) {
                cache.bytes -= size;
            }
            if let Some(evict) = cache.evict.remove(&oldest) {
                expired.push(evict);
            }
        }
        expired
    });
    if !expired.is_empty() {
        cx.defer(move |cx| {
            for evict in expired {
                evict(cx);
            }
        });
    }
}

/// Evicts the least recently used pictures until total cached bytes are at or below `limit`.
pub fn trim_to(limit: usize, cx: &mut App) {
    let expired = CACHE.with(|cache| cache.borrow_mut().trim_to(limit));
    if !expired.is_empty() {
        cx.defer(move |cx| {
            for evict in expired {
                evict(cx);
            }
        });
    }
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
    fn trim_to_evicts_oldest_entries_down_to_limit() {
        let mut cache = Cache {
            sizes: HashMap::new(),
            order: VecDeque::new(),
            evict: HashMap::new(),
            bytes: 0,
        };
        for (id, size) in [(1, 10), (2, 20), (3, 30)] {
            cache.sizes.insert(id, size);
            cache.order.push_back(id);
            cache.evict.insert(id, Box::new(|_| {}));
            cache.bytes += size;
        }
        let evicted = cache.trim_to(35);
        assert_eq!(evicted.len(), 2);
        assert_eq!(cache.bytes, 30);
        assert!(!cache.sizes.contains_key(&1));
        assert!(!cache.sizes.contains_key(&2));
        assert!(cache.sizes.contains_key(&3));
        assert_eq!(cache.order.iter().copied().collect::<Vec<_>>(), vec![3]);

        let mut evicted = cache.trim_to(0);
        assert_eq!(evicted.len(), 1);
        assert_eq!(cache.bytes, 0);
        assert!(cache.sizes.is_empty());
        assert!(cache.order.is_empty());

        cache.sizes.insert(99, 0);
        cache.order.push_back(99);
        cache.evict.insert(99, Box::new(|_| {}));
        evicted = cache.trim_to(0);
        assert_eq!(evicted.len(), 1);
        assert!(cache.sizes.is_empty());
        assert!(cache.order.is_empty());
    }
}
