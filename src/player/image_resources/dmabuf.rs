//! Linux window adapter. Only this module knows both sides of the handoff.
use std::{
    any::Any,
    sync::{Arc, LazyLock, Mutex, OnceLock},
};

use anyhow::{Context as _, Result};
use gpui::{PlatformAtlas, RenderImage};
use gpui_renderer_wgpu::{
    DmaBufDescriptor, DmaBufImporter, DmaBufTexture, PendingDmaBufTexture, WgpuAtlas,
};
use tiny_playback::{DmaBufFrame, DmaBufOutput, DmaBufTarget, VideoDestination};

struct Output(DmaBufImporter);
struct Target {
    pending: Mutex<Option<PendingDmaBufTexture>>,
    ready: OnceLock<DmaBufTexture>,
}

static ASYNC_IMPORT: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("TINY_PLAYER_DMABUF_ASYNC").is_none_or(|v| v != "0"));

pub(super) fn destination(atlas: &dyn PlatformAtlas) -> Option<VideoDestination> {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    if *DISABLED.get_or_init(|| std::env::var_os("TINY_PLAYER_DMABUF").is_some_and(|v| v == "0")) {
        return None;
    }
    let atlas = (atlas as &dyn Any).downcast_ref::<WgpuAtlas>()?;
    Some(VideoDestination::dma_buf(Output(atlas.dma_buf_importer())))
}

pub(super) fn image(frame: DmaBufFrame) -> Result<Arc<RenderImage>> {
    let texture = frame
        .target::<Target>()
        .context("unexpected video output backend")?
        .ready
        .get()
        .context("DMA-BUF import incomplete")?;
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
        let descriptor = DmaBufDescriptor {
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
        };
        let target = if *ASYNC_IMPORT {
            Target {
                pending: Mutex::new(Some(unsafe { self.0.begin_import(descriptor, ready)? })),
                ready: OnceLock::new(),
            }
        } else {
            Target {
                pending: Mutex::new(None),
                ready: OnceLock::from(unsafe { self.0.import(descriptor, ready)? }),
            }
        };
        Ok(Arc::new(target))
    }
}

// SAFETY: the worker requires exclusive access after all frame leases expire.
// All queue submissions go through the same wgpu queue as the window.
unsafe impl DmaBufTarget for Target {
    fn poll_import(&self) -> Result<bool> {
        let mut pending = self.pending.lock().expect("DMA-BUF import poisoned");
        let Some(import) = pending.as_mut() else {
            return Ok(true);
        };
        let Some(texture) = import.try_finish()? else {
            return Ok(false);
        };
        self.ready
            .set(texture)
            .map_err(|_| anyhow::anyhow!("duplicate DMA-BUF import"))?;
        *pending = None;
        Ok(true)
    }

    fn release(&mut self, done: u64) -> Result<()> {
        unsafe {
            self.ready
                .get_mut()
                .context("DMA-BUF import incomplete")?
                .release(done)
        }
    }

    fn acquire(&mut self, ready: u64) -> Result<()> {
        unsafe {
            self.ready
                .get_mut()
                .context("DMA-BUF import incomplete")?
                .acquire(ready)
        }
    }
}

#[cfg(test)]
mod tests;
