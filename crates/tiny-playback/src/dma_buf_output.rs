//! Linux presentation protocol. No native decoder surface or graphics device
//! crosses the boundary. The sink imports each output allocation just once.
use std::{any::Any, os::fd::OwnedFd, sync::Arc};

use anyhow::Result;

use crate::RenderSize;

/// A single-plane DRM ARGB8888 (BGRA8 on little endian) output allocation.
/// The image was handed to VK_QUEUE_FAMILY_EXTERNAL in GENERAL layout.
pub struct DmaBufDescriptor {
    pub size: RenderSize,
    pub uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub memory: OwnedFd,
    pub modifier: u64,
    pub pitch: u64,
    pub offset: u64,
    /// Vulkan OPAQUE_FD, permanently importable timeline semaphore.
    pub timeline: OwnedFd,
    /// Keep alive until the imported memory is no longer used by the GPU.
    pub owner: Arc<dyn Any + Send + Sync>,
}

/// A destination device and its texture cache. Methods run on the video worker.
///
/// # Safety
/// A successful import must acquire the image at `ready` before sampling it,
/// preserve the owner and honor the exclusive transfers in [`DmaBufTarget`].
pub unsafe trait DmaBufOutput: Send + Sync {
    /// Unique for this device and cache. Change it on reset or device loss.
    fn epoch(&self) -> u64;
    /// # Safety
    /// The image and semaphore must meet the descriptor and handoff contract.
    unsafe fn import(&self, desc: DmaBufDescriptor, ready: u64) -> Result<Arc<dyn DmaBufTarget>>;
}

/// The consumer half of one reusable allocation.
///
/// # Safety
/// Acquire waits for `ready` before reading. Release transfers back to EXTERNAL
/// in GENERAL and signals `done` only after the last read and ownership barrier.
/// No further use is allowed until a successful acquire.
pub unsafe trait DmaBufTarget: Any + Send + Sync {
    /// Called on the video worker after import, before publishing any lease.
    /// Return false while the initial acquisition is pending, without waiting.
    /// On error the worker retires the slot and retries the input as BGRA.
    /// Synchronous sinks are ready as soon as import succeeds.
    fn poll_import(&self) -> Result<bool> {
        Ok(true)
    }

    fn release(&mut self, done: u64) -> Result<()>;
    fn acquire(&mut self, ready: u64) -> Result<()>;
}

/// Holding this lease prevents the renderer from overwriting a displayed frame.
pub struct DmaBufFrame {
    pub(crate) target: Arc<dyn DmaBufTarget>,
    pub(crate) size: RenderSize,
    pub(crate) epoch: u64,
    pub(crate) imported: bool,
}

impl DmaBufFrame {
    /// Retrieve the sink's own texture without exposing the producer device.
    pub fn target<T: DmaBufTarget>(&self) -> Option<&T> {
        (&*self.target as &dyn Any).downcast_ref()
    }
}

impl std::fmt::Debug for DmaBufFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmaBufFrame").finish_non_exhaustive()
    }
}
