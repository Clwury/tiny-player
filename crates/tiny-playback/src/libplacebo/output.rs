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
    key: Option<(u64, RenderSize)>,
    disabled: Option<u64>,
    // Keep at most one decoder surface until the next render. It can then
    // usually retire without waiting for the producer queue to go idle.
    previous_input: Option<dmabuf::DmaBufSourceFrame>,
}

impl OutputPool {
    pub(super) fn clear(&mut self) {
        self.slots.clear();
        self.previous_input.take();
        self.key = None;
    }

    fn prepare(&mut self, epoch: u64, size: RenderSize) -> bool {
        if self.disabled == Some(epoch) {
            return false;
        }
        if self.key != Some((epoch, size)) {
            self.clear();
            self.key = Some((epoch, size));
            self.disabled = None;
        }
        true
    }
}

impl LibplaceboToneMapper {
    pub(crate) fn render_external(
        &mut self,
        input: &DecodedFrame,
        size: RenderSize,
        output: &dyn Output,
        timing: &mut RenderTiming,
    ) -> Result<Option<Frame>> {
        timing.enter(Stage::PoolPrepare);
        let epoch = output.epoch();
        if size.width == 0 || size.height == 0 || !self.output.prepare(epoch, size) {
            return Ok(None);
        }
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
        timing.enter(Stage::Input);
        let rendered = unsafe {
            match &input.pixels {
                FramePixels::RawVideo(raw) => {
                    let source = self.upload_source_frame(raw, input.size, timing)?;
                    timing.render_image(self.renderer, &source.frame, &target)
                }
                FramePixels::DmaBufVideo(dmabuf) => {
                    let source = self.import_dmabuf_source_frame(dmabuf, input.size, timing)?;
                    let rendered = timing.render_image(self.renderer, &source.frame, &target);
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
                    let rendered = timing.render_image(self.renderer, &source.frame, &target);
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
                timing.enter(Stage::Other);
                if self.output.slots.is_empty() && available.is_none() {
                    tracing::info!(
                        ?size,
                        epoch,
                        backend = BACKEND,
                        "video output: shared BGRA8, external timeline"
                    );
                }
                self.output.slots.push(slot);
                Ok(Some(frame))
            }
            Err(error) => Ok(self.disable_output(epoch, error)),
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
        assert!(pool.prepare(7, size));
        pool.clear();
        pool.disabled = Some(7);
        assert!(!pool.prepare(
            7,
            RenderSize {
                width: 640,
                height: 360
            }
        ));
        assert!(pool.prepare(8, size));
        assert_eq!(pool.disabled, None);
        assert_eq!(pool.key, Some((8, size)));
    }
}
