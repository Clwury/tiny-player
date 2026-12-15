//! Linux window adapter. Only this module knows both sides of the handoff.
use std::{
    any::Any,
    sync::{Arc, OnceLock},
};

use anyhow::{Context as _, Result};
use gpui::{PlatformAtlas, RenderImage};
use gpui_renderer_wgpu::{DmaBufDescriptor, DmaBufImporter, DmaBufTexture, WgpuAtlas};
use tiny_playback::{DmaBufFrame, DmaBufOutput, DmaBufTarget, VideoDestination};

struct Output(DmaBufImporter);
struct Target(DmaBufTexture);

pub(super) fn destination(atlas: &dyn PlatformAtlas) -> Option<VideoDestination> {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    if *DISABLED.get_or_init(|| std::env::var_os("TINY_PLAYER_DMABUF").is_some_and(|v| v == "0")) {
        return None;
    }
    let atlas = (atlas as &dyn Any).downcast_ref::<WgpuAtlas>()?;
    Some(VideoDestination::dma_buf(Output(atlas.dma_buf_importer())))
}

pub(super) fn image(frame: DmaBufFrame) -> Result<Arc<RenderImage>> {
    let texture = &frame
        .target::<Target>()
        .context("unexpected video output backend")?
        .0;
    Ok(Arc::new(RenderImage::from_external_tile(
        texture.tile(),
        texture.epoch(),
        frame,
    )))
}

// SAFETY: wgpu permanently imports the timeline and takes ownership of the
// exported image lease. Nothing in the app can access the native handles.
unsafe impl DmaBufOutput for Output {
    fn epoch(&self) -> u64 {
        self.0.epoch()
    }

    unsafe fn import(
        &self,
        desc: tiny_playback::DmaBufDescriptor,
        ready: u64,
    ) -> Result<Arc<dyn DmaBufTarget>> {
        let texture = unsafe {
            self.0.import(
                DmaBufDescriptor {
                    memory: desc.memory,
                    timeline: desc.timeline,
                    uuid: desc.uuid,
                    driver_uuid: desc.driver_uuid,
                    width: desc.size.width,
                    height: desc.size.height,
                    modifier: desc.modifier,
                    pitch: desc.pitch,
                    offset: desc.offset,
                    owner: desc.owner,
                },
                ready,
            )?
        };
        Ok(Arc::new(Target(texture)))
    }
}

// SAFETY: the worker requires exclusive access after all frame leases expire.
// All queue submissions go through the same wgpu queue as the window.
unsafe impl DmaBufTarget for Target {
    fn release(&mut self, done: u64) -> Result<()> {
        unsafe { self.0.release(done) }
    }

    fn acquire(&mut self, ready: u64) -> Result<()> {
        unsafe { self.0.acquire(ready) }
    }
}

#[cfg(test)]
mod tests;
