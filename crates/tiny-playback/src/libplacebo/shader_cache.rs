//! Reuse libplacebo's compiled objects across independent Linux renderers.
use std::sync::OnceLock;

use super::ffi;

// The cache must outlive every attached GPU, including outstanding output leases.
// Retain one bounded cache for the first identified GPU until process exit.
static CACHE: OnceLock<Cache> = OnceLock::new();

struct Cache {
    uuid: [u8; 16],
    handle: ffi::pl_cache,
}

// SAFETY: libplacebo documents pl_cache as thread-safe (libplacebo/cache.h).
// We install no callbacks, log or thread-local state. Only Drop destroys it.
unsafe impl Send for Cache {}
unsafe impl Sync for Cache {}

impl Drop for Cache {
    fn drop(&mut self) {
        unsafe { ffi::pl_cache_destroy(&mut self.handle) };
    }
}

fn for_device(slot: &OnceLock<Cache>, uuid: [u8; 16]) -> Option<&Cache> {
    if uuid == [0; 16] {
        return None;
    }
    let cache = slot.get_or_init(|| {
        let params = ffi::pl_cache_params {
            max_object_size: 256 * 1024,
            max_total_size: 1024 * 1024,
            ..unsafe { ffi::pl_cache_default_params }
        };
        Cache {
            uuid,
            handle: unsafe { ffi::pl_cache_create(&params) },
        }
    });
    (cache.uuid == uuid).then_some(cache)
}

/// # Safety
/// `gpu` must be a live, newly created libplacebo GPU, before its first pass.
pub(super) unsafe fn attach(gpu: ffi::pl_gpu) {
    if let Some(cache) = for_device(&CACHE, unsafe { (*gpu).uuid }) {
        unsafe { ffi::pl_gpu_set_cache(gpu, cache.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_and_only_shared_by_the_first_known_device() {
        let slot = OnceLock::new();
        assert!(for_device(&slot, [0; 16]).is_none());
        assert!(slot.get().is_none());
        let first = for_device(&slot, [1; 16]).unwrap();
        assert!(!first.handle.is_null());
        let params = unsafe { &(*first.handle).params };
        assert_eq!(params.max_object_size, 256 * 1024);
        assert_eq!(params.max_total_size, 1024 * 1024);
        assert!(for_device(&slot, [0; 16]).is_none());
        assert!(for_device(&slot, [2; 16]).is_none());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert_eq!(for_device(&slot, [1; 16]).unwrap().handle, first.handle);
            });
        });
    }
}
