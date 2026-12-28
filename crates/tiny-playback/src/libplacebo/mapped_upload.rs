//! Optional CPU-visible Vulkan transfer buffers for VA-API copyback.
//! The decoder only borrows a pool published by its own video output.
use std::{
    ffi::c_void,
    mem, ptr,
    sync::{Arc, Mutex, Weak},
};

use super::{ContextOwner, LibplaceboToneMapper, RawVideoPlanes, ffi, ffmpeg_ffi as av};

const MIB: usize = 1024 * 1024;
const MAX_SLOTS: usize = 24;

#[derive(Clone, Default)]
pub(crate) struct UploadLink(Arc<Mutex<Weak<UploadPool>>>);

pub(super) struct UploadPool {
    context: ContextOwner,
    budget: usize,
    slots: Mutex<Vec<Arc<Buffer>>>,
}

struct Buffer {
    context: ContextOwner,
    buf: ffi::pl_buf,
    layout: Layout,
}

// SAFETY: only created on a thread-safe pl_gpu. The pool lends a buffer to
// exactly one AVBuffer at a time. A slot can be written again only after the
// last AVBufferRef is gone AND libplacebo reports no outstanding GPU access.
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Drop for Buffer {
    fn drop(&mut self) {
        // The context outlives even frames retained after a renderer reset.
        unsafe { ffi::pl_buf_destroy((*self.context.vulkan).gpu, &mut self.buf) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Layout {
    pitch: i32,
    chroma: usize,
    size: usize,
}

impl Layout {
    fn new(width: i32, height: i32, format: av::AVPixelFormat) -> Option<Self> {
        let bytes = match format {
            av::AVPixelFormat::AV_PIX_FMT_NV12 => 1,
            av::AVPixelFormat::AV_PIX_FMT_P010LE => 2,
            _ => return None,
        };
        if width <= 0 || height <= 0 {
            return None;
        }
        let pitch = (width as usize)
            .checked_mul(bytes)?
            .checked_next_multiple_of(64)?;
        // Keep independent SIMD padding at both plane ends, including odd sizes.
        let plane = |h: usize| pitch.checked_mul(h)?.checked_add(64);
        let chroma = plane(height as usize)?;
        let size = chroma.checked_add(plane((height as usize).div_ceil(2))?)?;
        Some(Self {
            pitch: pitch.try_into().ok()?,
            chroma,
            size,
        })
    }
}

impl UploadPool {
    pub(super) fn new(context: &ContextOwner) -> Option<Arc<Self>> {
        let mib = std::env::var("TINY_PLAYER_VAAPI_UPLOAD_MIB")
            .ok()?
            .parse::<usize>()
            .ok()?;
        let limits = unsafe { &(*(*context.vulkan).gpu).limits };
        if !(1..=256).contains(&mib)
            || !limits.thread_safe
            || !limits.buf_transfer
            || !limits.host_cached
            || context._decode.is_some()
        {
            return None;
        }
        Some(Arc::new(Self {
            context: context.clone(),
            budget: mib * MIB,
            slots: Mutex::default(),
        }))
    }

    fn take(&self, layout: Layout) -> Option<Arc<Buffer>> {
        let gpu = unsafe { (*self.context.vulkan).gpu };
        if layout.size > self.budget || layout.size > unsafe { (*gpu).limits.max_mapped_size } {
            return None;
        }
        let mut slots = self.slots.try_lock().ok()?;
        // Resolution changes can leave some old frames in flight. Account
        // for those bytes until their FFmpeg and GPU users have finished.
        let idle = |s: &mut Arc<Buffer>| {
            Arc::get_mut(s).is_some() && !unsafe { ffi::pl_buf_poll(gpu, s.buf, 0) }
        };
        slots.retain_mut(|s| s.layout == layout || !idle(s));
        for slot in slots.iter_mut() {
            if slot.layout == layout && idle(slot) {
                return Some(slot.clone());
            }
        }
        let fits = |slots: &[Arc<Buffer>]| {
            slots.len() < MAX_SLOTS
                && slots.iter().map(|s| s.layout.size).sum::<usize>() <= self.budget - layout.size
        };
        if !fits(&slots) {
            return None;
        }
        // One decoder produces these frames. Do not hold the slots lock
        // over driver allocation while the presenter looks up another plane.
        drop(slots);
        let params = ffi::pl_buf_params {
            size: layout.size,
            host_mapped: true,
            host_readable: true,
            host_writable: true,
            memory_type: ffi::pl_buf_mem_type_PL_BUF_MEM_HOST,
            ..unsafe { mem::zeroed() }
        };
        let buf = unsafe { ffi::pl_buf_create(gpu, &params) };
        if buf.is_null() {
            return None;
        }
        let slot = Arc::new(Buffer {
            context: self.context.clone(),
            buf,
            layout,
        });
        let data = unsafe { (*buf).data };
        if data.is_null() || !data.addr().is_multiple_of(64) {
            return None;
        }
        let mut slots = self.slots.try_lock().ok()?;
        if !fits(&slots) {
            return None;
        }
        slots.push(slot.clone());
        Some(slot)
    }
}

unsafe extern "C" fn release(opaque: *mut c_void, _: *mut u8) {
    // SAFETY: exactly one strong reference was passed to av_buffer_create.
    unsafe { drop(Arc::from_raw(opaque.cast::<Buffer>())) };
}

impl UploadLink {
    /// SAFETY: `src` is a live VA-API frame. `dst` is an empty software frame
    /// whose format was selected from that VA-API frames context.
    pub(crate) unsafe fn prepare(&self, dst: *mut av::AVFrame, src: *const av::AVFrame) -> bool {
        let Some(pool) = self.0.try_lock().ok().and_then(|p| p.upgrade()) else {
            return false;
        };
        let (src, dst) = unsafe { (&*src, &mut *dst) };
        let frames = unsafe { &*(*src.hw_frames_ctx).data.cast::<av::AVHWFramesContext>() };
        if dst.format != frames.sw_format as i32
            || src.width <= 0
            || src.height <= 0
            || src.width > frames.width
            || src.height > frames.height
        {
            return false;
        }
        let Some(slot) = Layout::new(frames.width, frames.height, frames.sw_format)
            .and_then(|layout| pool.take(layout))
        else {
            return false;
        };
        if !Self::attach(dst, slot) {
            return false;
        }
        dst.width = src.width;
        dst.height = src.height;
        true
    }

    fn attach(dst: &mut av::AVFrame, slot: Arc<Buffer>) -> bool {
        let layout = slot.layout;
        let data = unsafe { (*slot.buf).data };
        let opaque = Arc::into_raw(slot).cast_mut().cast::<c_void>();
        let buffer = unsafe { av::av_buffer_create(data, layout.size, Some(release), opaque, 0) };
        if buffer.is_null() {
            unsafe { release(opaque, data) };
            return false;
        }
        dst.buf[0] = buffer;
        dst.linesize[..2].fill(layout.pitch);
        dst.data[0] = data;
        dst.data[1] = unsafe { data.add(layout.chroma) };
        true
    }
}

impl LibplaceboToneMapper {
    pub(crate) fn publish_upload_pool(&self, link: &UploadLink) {
        if let Some(pool) = &self.upload_pool
            && let Ok(mut current) = link.0.try_lock()
        {
            *current = Arc::downgrade(pool);
        }
    }

    pub(super) fn use_mapped_plane(
        &self,
        planes: &RawVideoPlanes,
        index: usize,
        plane: &mut ffi::pl_plane_data,
    ) {
        let (Some(pool), RawVideoPlanes::Copyback { frame, .. }) = (&self.upload_pool, planes)
        else {
            return;
        };
        let frame = unsafe { &*frame.as_ptr() };
        if index > 1 || frame.buf[0].is_null() {
            return;
        }
        // Never dereference opaque data from an arbitrary FFmpeg buffer.
        // Only accept an existing allocation owned by this exact renderer.
        let opaque = unsafe { av::av_buffer_get_opaque(frame.buf[0]) };
        let Ok(slots) = pool.slots.lock() else {
            return;
        };
        let Some(slot) = slots
            .iter()
            .find(|s| Arc::as_ptr(s).cast_mut().cast::<c_void>() == opaque)
        else {
            return;
        };
        let offset = if index == 0 { 0 } else { slot.layout.chroma };
        if plane.row_stride != slot.layout.pitch as usize
            || plane.pixels != unsafe { (*slot.buf).data.add(offset) }.cast()
        {
            return;
        }
        plane.pixels = ptr::null();
        plane.buf = slot.buf;
        plane.buf_offset = offset;
    }
}

#[cfg(test)]
mod tests;
