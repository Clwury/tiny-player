//! Both platforms use the same bounded pool and keep input import policy
//! independent of output sharing. Each slot owns one reusable GPU allocation.
use super::*;
use crate::render_host::{DecodedFrame, FramePixels};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod win32;

#[cfg(target_os = "linux")]
use {
    crate::{DmaBufFrame as Frame, DmaBufOutput as Output},
    linux::Slot,
};
#[cfg(target_os = "windows")]
use {
    crate::{Win32Frame as Frame, Win32Output as Output},
    win32::Slot,
};

#[cfg(target_os = "linux")]
const BACKEND: &str = "DMA-BUF";
#[cfg(target_os = "windows")]
const BACKEND: &str = "D3D11";

const MAX_SLOTS: usize = 3;
const EXTERNAL: u32 = u32::MAX - 1; // VK_QUEUE_FAMILY_EXTERNAL
const GENERAL: ffi::VkImageLayout = ffi::VkImageLayout_VK_IMAGE_LAYOUT_GENERAL;

// D3D11 can draw a frame zero or many times. The last submitted signal is
// the only safe starting point for the next Vulkan write. MAX means device loss.
#[cfg(any(target_os = "windows", test))]
fn next_win32_signal(previous: u64, done: u64) -> Result<u64> {
    anyhow::ensure!(
        (previous != 0 || done == 0) && done >= previous && done < u64::MAX - 1,
        "invalid D3D11 completion {done} for frame {previous}"
    );
    Ok(done + 1)
}

#[derive(Default)]
pub(super) struct OutputPool {
    slots: Vec<Slot>,
    #[cfg(target_os = "linux")]
    resizing: bool,
    #[cfg(target_os = "linux")]
    scaler: scaling::Controller,
    #[cfg(target_os = "linux")]
    cached: Vec<(RenderSize, Vec<Slot>)>,
    #[cfg(target_os = "linux")]
    retirement: linux::Retirement,
    key: Option<(u64, RenderSize)>,
    disabled: Option<u64>,
    #[cfg(target_os = "linux")]
    pending_inputs: std::collections::VecDeque<dmabuf::DmaBufTextures>,
    #[cfg(target_os = "windows")]
    previous_input: Option<dmabuf::DmaBufSourceFrame>,
}

impl OutputPool {
    pub(super) fn clear(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.resizing = false;
            self.scaler = scaling::Controller::default();
            self.cached.clear();
            self.retirement = linux::Retirement::default();
        }
        self.slots.clear();
        #[cfg(target_os = "linux")]
        self.pending_inputs.clear();
        #[cfg(target_os = "windows")]
        self.previous_input.take();
        self.key = None;
    }

    fn prepare(&mut self, epoch: u64, size: RenderSize, resizing: bool) -> bool {
        #[cfg(target_os = "windows")]
        let _ = resizing;
        if self.disabled == Some(epoch) {
            return false;
        }
        // A size change on the same device must not drain unrelated work,
        // including pending VA inputs. Leases still gate reuse on cache hits.
        #[cfg(target_os = "linux")]
        if let Some((current, previous)) = self.key
            && current == epoch
            && previous != size
        {
            if self.resizing || resizing {
                self.swap_size(previous, size);
            } else {
                self.scaler = scaling::Controller::default();
                self.retirement.enqueue(mem::take(&mut self.slots));
                for (_, slots) in self.cached.drain(..) {
                    self.retirement.enqueue(slots);
                }
            }
            self.key = Some((epoch, size));
        }
        if self.key != Some((epoch, size)) {
            self.clear();
            self.key = Some((epoch, size));
            self.disabled = None;
        }
        #[cfg(target_os = "linux")]
        {
            self.resizing = resizing;
            self.retirement.poll();
        }
        true
    }

    #[cfg(target_os = "linux")]
    fn swap_size(&mut self, previous: RenderSize, size: RenderSize) {
        // Bound retained allocations even when several fullscreen sizes
        // were tried. Prefer the most recently used sizes.
        const MAX_SPARE_POOLS: usize = 3;
        let next = self
            .cached
            .iter()
            .position(|(cached, _)| *cached == size)
            .map(|i| self.cached.remove(i).1)
            .unwrap_or_default();
        let old = std::mem::replace(&mut self.slots, next);
        if old.is_empty() || !fits_cache(old.iter().map(Slot::allocation_bytes)) {
            self.retirement.enqueue(old);
            return;
        }
        self.cached.push((previous, old));
        while self.cached.len() > MAX_SPARE_POOLS
            || !fits_cache(
                self.cached
                    .iter()
                    .flat_map(|(_, slots)| slots)
                    .map(Slot::allocation_bytes),
            )
        {
            self.retirement.enqueue(self.cached.remove(0).1);
        }
    }
}

#[cfg(target_os = "linux")]
fn fits_cache(mut bytes: impl Iterator<Item = usize>) -> bool {
    // UHD, 1080p and 720p use ~129 MiB combined at three BGRA8 slots
    // each, before modifier and pitch alignment.
    const MAX_CACHED_BYTES: usize = 144 * 1024 * 1024;
    let mut remaining = MAX_CACHED_BYTES;
    bytes.all(|size| {
        if size == 0 || size > remaining {
            return false;
        }
        remaining -= size;
        true
    })
}

impl LibplaceboToneMapper {
    pub(crate) fn render_external(
        &mut self,
        input: &DecodedFrame,
        target: RenderSize,
        output: &dyn Output,
        #[cfg(target_os = "linux")] playback: scaling::Playback,
        #[cfg(target_os = "linux")] generation: u64,
        timing: &mut RenderTiming,
    ) -> Result<Option<Frame>> {
        #[cfg(target_os = "linux")]
        let started = std::time::Instant::now();
        timing.enter(Stage::PoolPrepare);
        let epoch = output.epoch();
        #[cfg(target_os = "linux")]
        let size = if self.output.key.is_some_and(|(current, _)| current == epoch) {
            self.output
                .scaler
                .output_size(playback, input.size, target, generation)
        } else {
            target
        };
        // Keep the alternate pool through both reduction and recovery.
        #[cfg(target_os = "linux")]
        let resizing = playback.resizing || size != target;
        #[cfg(target_os = "windows")]
        let (size, resizing) = (target, false);
        if size.width == 0 || size.height == 0 || !self.output.prepare(epoch, size, resizing) {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        let scaling = {
            let scaling = self
                .output
                .scaler
                .select(playback, input.size, target, generation);
            timing.measure_gpu = self.output.scaler.measuring();
            scaling
        };
        #[cfg(target_os = "windows")]
        let scaling = timing::Scaling::Quality;
        let available = self.output.slots.iter_mut().position(Slot::available);
        let mut slot = match available {
            Some(index) => self.output.slots.swap_remove(index),
            None if self.output.slots.len() >= MAX_SLOTS => {
                tracing::trace!("all external slots leased, using BGRA for this frame");
                return Ok(None);
            }
            None => {
                timing.enter(Stage::SlotNew);
                match Slot::new(self, size, output) {
                    Ok(slot) => slot,
                    Err(error) => return Ok(self.disable_output(epoch, error)),
                }
            }
        };
        timing.enter(Stage::SlotBegin);
        if let Err(error) = slot.begin(self.gpu) {
            return Ok(self.disable_output(epoch, error));
        }
        let target = unsafe { self.target_frame(size, slot.texture()) };
        #[cfg(target_os = "linux")]
        let mut submitted_input = None;
        timing.enter(Stage::Input);
        let rendered = unsafe {
            match &input.pixels {
                FramePixels::RawVideo(raw) => {
                    let source = self.upload_source_frame(raw, input.size, timing)?;
                    timing.render_image(self.renderer, &source.frame, &target, scaling)
                }
                FramePixels::DmaBufVideo(dmabuf) => {
                    let source = self.import_dmabuf_source_frame(dmabuf, input.size, timing)?;
                    let rendered =
                        timing.render_image(self.renderer, &source.frame, &target, scaling);
                    #[cfg(target_os = "linux")]
                    {
                        // pl_render_image has consumed the frame metadata.
                        // Only the imported planes and the VA lease remain.
                        submitted_input = Some(source.textures);
                    }
                    #[cfg(target_os = "windows")]
                    if let Some(previous) = self.output.previous_input.replace(source) {
                        timing.enter(Stage::InputRelease);
                        previous.retire(timing);
                    }
                    rendered
                }
                FramePixels::VulkanVideo(vulkan) => {
                    let mut source = match self.wrap_vulkan_source_frame(vulkan, input.size, timing)
                    {
                        Ok(source) => source,
                        // Keep the existing mode-specific input fallback policy.
                        Err(_) => return Ok(None),
                    };
                    let mut access = source.release_vulkan_images_for_render(vulkan)?;
                    let rendered =
                        timing.render_image(self.renderer, &source.frame, &target, scaling);
                    timing.enter(Stage::InputRelease);
                    source.hold_vulkan_images_after_render(self.gpu, &mut access)?;
                    rendered
                }
                FramePixels::Bgra8(_) => return Ok(None),
            }
        };
        timing.enter(Stage::Other);
        if !rendered {
            return Ok(self.disable_output(epoch, anyhow!("libplacebo external render failed")));
        }
        match slot.present(self.gpu, size, output, timing) {
            Ok(frame) => {
                // Even a zero-timeout Vulkan poll can flush queued commands.
                // Submit the output timeline signal before probing old inputs.
                #[cfg(target_os = "linux")]
                if submitted_input.is_some() || !self.output.pending_inputs.is_empty() {
                    dmabuf::retire_inputs(&mut self.output.pending_inputs, submitted_input, timing);
                }
                timing.enter(Stage::Other);
                if self.output.slots.is_empty() && available.is_none() {
                    tracing::info!(
                        ?size,
                        epoch,
                        backend = BACKEND,
                        "video output: shared BGRA8, external timeline"
                    );
                }
                #[cfg(target_os = "linux")]
                self.output.scaler.observe(
                    started.elapsed(),
                    timing.gpu_time,
                    timing.previous_input_busy(),
                );
                self.output.slots.push(slot);
                Ok(Some(frame))
            }
            Err(error) => Ok(self.disable_output(epoch, error)),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn has_pending_retirements(&self) -> bool {
        !self.output.pending_inputs.is_empty() || !self.output.retirement.is_empty()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn poll_retirements(&mut self, timing: &mut RenderTiming) {
        self.output.retirement.poll();
        if !self.output.pending_inputs.is_empty() {
            dmabuf::retire_inputs(&mut self.output.pending_inputs, None, timing);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn has_spare_output_slot(&mut self) -> bool {
        self.output.slots.len() < MAX_SLOTS || self.output.slots.iter_mut().any(Slot::available)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn cancel_imports(&mut self) {
        self.output.clear();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fail_import(&mut self, epoch: u64, error: anyhow::Error) {
        // A later request can already have replaced the window device.
        if self.output.key.is_some_and(|(current, _)| current == epoch) {
            self.disable_output(epoch, error);
        }
    }

    fn disable_output(&mut self, epoch: u64, error: anyhow::Error) -> Option<Frame> {
        self.output.clear();
        self.output.disabled = Some(epoch);
        tracing::warn!(error = %format_args!("{error:#}"), epoch, backend = BACKEND, "shared output unavailable, using BGRA readback");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn cached_pool_is_bounded_and_invalidated_on_device_change_or_clear() {
        let mib = 1024 * 1024;
        assert!(fits_cache([16 * mib; 3].into_iter()));
        assert!(fits_cache([3840 * 2160 * 4; MAX_SLOTS].into_iter()));
        assert!(fits_cache([32 * mib; MAX_SLOTS].into_iter()));
        let pools = [3840 * 2160, 1920 * 1080, 1280 * 720];
        assert!(fits_cache(
            pools.into_iter().flat_map(|pixels| [pixels * 4; MAX_SLOTS])
        ));
        assert!(fits_cache([144 * mib].into_iter()));
        assert!(!fits_cache([96 * mib, 48 * mib, 1].into_iter()));
        assert!(!fits_cache([7680 * 4320 * 4; MAX_SLOTS].into_iter()));
        assert!(!fits_cache([0, mib].into_iter()));
        assert!(!fits_cache([mib, usize::MAX].into_iter()));

        let mut pool = OutputPool::default();
        let small = RenderSize {
            width: 1280,
            height: 720,
        };
        let large = RenderSize {
            width: 3840,
            height: 2160,
        };
        assert!(pool.prepare(1, small, true));
        pool.cached.push((large, Vec::with_capacity(MAX_SLOTS)));
        assert!(pool.prepare(2, large, false));
        assert_eq!(pool.slots.capacity(), 0);
        assert!(pool.cached.is_empty());
        assert!(!pool.resizing);
        // Going back to the windowed size may be the very first resize
        // request. The spare allocation is identified by its capacity here.
        pool.cached.push((small, Vec::with_capacity(MAX_SLOTS)));
        let window = RenderSize {
            width: 1920,
            height: 1080,
        };
        pool.cached.push((window, Vec::with_capacity(1)));
        assert!(pool.prepare(2, small, true));
        assert_eq!(pool.slots.capacity(), MAX_SLOTS);
        assert_eq!(pool.cached.len(), 1);
        assert!(pool.prepare(2, window, false));
        assert_eq!(pool.slots.capacity(), 1);
        assert!(pool.cached.is_empty());
        pool.cached.push((large, Vec::new()));
        pool.clear();
        assert!(pool.cached.is_empty());
    }

    #[test]
    fn win32_timeline_follows_skipped_frames_and_repeated_draws() {
        let first = next_win32_signal(0, 0).unwrap();
        assert_eq!(first, 1);
        let skipped = next_win32_signal(first, first).unwrap();
        assert_eq!(skipped, 2);
        let redrawn = next_win32_signal(skipped, skipped + 3).unwrap();
        assert_eq!(redrawn, 6);
        assert!(next_win32_signal(0, 1).is_err());
        assert!(next_win32_signal(redrawn, redrawn - 1).is_err());
        assert!(next_win32_signal(redrawn, u64::MAX - 1).is_err());
        assert!(next_win32_signal(redrawn, u64::MAX).is_err());
    }

    #[test]
    fn failed_output_retries_only_after_device_replacement() {
        let mut pool = OutputPool::default();
        let size = RenderSize {
            width: 320,
            height: 180,
        };
        assert!(pool.prepare(7, size, false));
        pool.clear();
        pool.disabled = Some(7);
        assert!(!pool.prepare(
            7,
            RenderSize {
                width: 640,
                height: 360,
            },
            false
        ));
        assert!(pool.prepare(8, size, false));
        assert_eq!(pool.disabled, None);
        assert_eq!(pool.key, Some((8, size)));
    }
}
