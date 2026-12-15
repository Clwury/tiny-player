//! Adapt the GPUI window's D3D11 atlas to the engine's Win32 handle contract.
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use gpui::{PlatformAtlas, RenderImage};
use gpui_renderer_d3d11::{SharedVideoDevice, SharedVideoTexture};
use tiny_playback::{
    RenderSize, VideoDestination, Win32Allocation, Win32Frame, Win32Output, Win32Target,
};

struct Output(SharedVideoDevice);
struct Target(SharedVideoTexture);

pub(super) fn destination(atlas: &dyn PlatformAtlas) -> Option<VideoDestination> {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    if *DISABLED
        .get_or_init(|| std::env::var_os("TINY_PLAYER_D3D11_SHARED").is_some_and(|v| v == "0"))
    {
        return None;
    }
    Some(VideoDestination::win32(Output(
        SharedVideoDevice::from_atlas(atlas)?,
    )))
}

pub(super) fn image(frame: Win32Frame) -> Result<Arc<RenderImage>> {
    let texture = &frame
        .target::<Target>()
        .context("unexpected Win32 video backend")?
        .0;
    Ok(Arc::new(RenderImage::from_external_tile(
        texture.tile(),
        texture.epoch(),
        frame,
    )))
}

// SAFETY: the renderer validates the LUID, creates a dedicated BGRA8 render
// target with a fresh shared fence, and retains both COM objects in Target.
unsafe impl Win32Output for Output {
    fn epoch(&self) -> u64 {
        self.0.epoch()
    }

    fn allocate(&self, size: RenderSize, adapter_luid: [u8; 8]) -> Result<Win32Allocation> {
        let (target, texture, fence) = self.0.allocate(adapter_luid, size.width, size.height)?;
        Ok(Win32Allocation {
            texture,
            fence,
            target: Arc::new(Target(target)),
        })
    }
}

// SAFETY: GPUI retains the lease in each scene. The D3D11 renderer orders
// every draw between a GPU wait and a new signal, including cached redraws.
unsafe impl Win32Target for Target {
    fn last_signal(&self) -> Result<u64> {
        self.0.last_signal()
    }

    unsafe fn publish(&mut self, ready: u64) -> Result<()> {
        // SAFETY: Win32Target::publish requires this exact ownership transfer.
        unsafe { self.0.publish(ready) }
    }
}

#[cfg(test)]
mod tests;
