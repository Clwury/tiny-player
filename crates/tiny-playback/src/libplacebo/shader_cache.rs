//! Reuse libplacebo's compiled objects across independent Linux renderers.
use std::sync::OnceLock;

use super::{LibplaceboToneMapper, RenderSize, RenderTiming, ffi};
use crate::render_host::{
    FrameColor, RawVideoChromaSite, RawVideoFormat, RawVideoFrame, RawVideoPlane, RawVideoPlanes,
    RawVideoRange,
};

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

// Match the two scaling ratios without allocating a full video frame. A
// different shader selection just misses the cache on the real render.
const SIDE: u32 = 256;

fn scaled_target(source: RenderSize, target: RenderSize) -> Option<RenderSize> {
    let axis = |input: u32, output: u32| {
        if output == 0 || output > input {
            return None;
        }
        let n = (u64::from(output) * u64::from(SIDE) + u64::from(input / 2)) / u64::from(input);
        (n >= 16).then_some(n as u32)
    };
    Some(RenderSize {
        width: axis(source.width, target.width)?,
        height: axis(source.height, target.height)?,
    })
}

impl LibplaceboToneMapper {
    pub(crate) fn cold_copyback_target(
        info: &crate::PlaybackVideoInfo,
        target: RenderSize,
    ) -> Option<RenderSize> {
        if CACHE.get().is_some()
            || !info.hardware_accelerated
            || info.hardware_decode_backend != Some(crate::HardwareDecodeBackend::Vaapi)
            || info.codec != "h264"
            || !matches!(info.pixel_format.as_deref(), Some("yuv420p" | "nv12"))
            || !matches!(
                info.color_transfer.as_deref(),
                None | Some("bt709" | "unknown")
            )
        {
            return None;
        }
        scaled_target(info.size, target)
    }

    pub(crate) fn warm_copyback_shaders(target: RenderSize) -> anyhow::Result<()> {
        // No waiting on another presenter's warmup, even across GPU failures.
        static STARTED: OnceLock<()> = OnceLock::new();
        if CACHE.get().is_some() || STARTED.set(()).is_err() {
            return Ok(());
        }
        let mut scratch = Self::new()?;
        if CACHE.get().is_none() {
            return Ok(());
        }
        let stride = SIDE as usize;
        let plane = |value: u8, rows: usize| RawVideoPlane {
            data: vec![value; stride * rows].into(),
            stride,
        };
        let black = RawVideoFrame {
            format: RawVideoFormat::Nv12,
            color: FrameColor::Sdr,
            range: RawVideoRange::Limited,
            chroma_site: RawVideoChromaSite::Left,
            metadata: None,
            planes: RawVideoPlanes::Owned(vec![plane(16, stride), plane(128, stride / 2)]),
        };
        // The temporary renderer never owns a display lease, real pixels or
        // decoder link. Only the bounded compiled objects survive its drop.
        scratch.tone_map_to_bgra8(
            &black,
            RenderSize {
                width: SIDE,
                height: SIDE,
            },
            target,
            &mut RenderTiming::default(),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shader_template_is_bounded_and_preserves_each_scale_axis() {
        let size = |width, height| RenderSize { width, height };
        let wide = size(3840, 1632);
        assert_eq!(scaled_target(wide, size(941, 400)), Some(size(63, 63)));
        assert_eq!(
            scaled_target(size(1280, 720), size(941, 400)),
            Some(size(188, 142))
        );
        assert_eq!(scaled_target(wide, wide), Some(size(256, 256)));
        assert_eq!(scaled_target(wide, size(0, 400)), None);
        assert_eq!(scaled_target(size(0, 0), size(0, 0)), None);
        assert_eq!(scaled_target(wide, size(4000, 1632)), None);
        assert_eq!(scaled_target(wide, size(20, 20)), None);
        assert_eq!(
            scaled_target(size(u32::MAX, 1), size(u32::MAX, 1)),
            Some(size(256, 256))
        );
    }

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
