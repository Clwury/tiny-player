//! Consumer-owned Win32 output. The playback engine imports native handles
//! without depending on the windowing framework or a particular COM binding.
use std::{any::Any, os::windows::io::OwnedHandle, sync::Arc};

use anyhow::Result;

use crate::RenderSize;

/// One dedicated NT texture handle, its fence, and the owning registration.
pub struct Win32Allocation {
    pub texture: OwnedHandle,
    pub fence: OwnedHandle,
    pub target: Arc<dyn Win32Target>,
}

/// Allocator for one presentation device. Called on the video worker.
///
/// # Safety
/// The texture must belong to the specified adapter and be a shared, single
/// mip, single layer, single sample B8G8R8A8_UNORM render target and SRV.
/// The shared D3D11 fence starts at zero. Both must live with the target.
/// Each successful allocation must have independent storage and synchronization.
pub unsafe trait Win32Output: Send + Sync {
    /// Unique across windows. Must change when the device is replaced.
    fn epoch(&self) -> u64;

    fn allocate(&self, size: RenderSize, adapter_luid: [u8; 8]) -> Result<Win32Allocation>;
}

/// The consumer half of one reusable D3D11 texture.
///
/// # Safety
/// Every draw must retain the frame lease through submission, wait for the
/// published value, and submit a strictly increasing signal after sampling.
/// On failure the target must refuse reuse. No reads after lease retirement.
pub unsafe trait Win32Target: Any + Send + Sync {
    /// Latest submitted signal, including producer completion for unseen frames.
    fn last_signal(&self) -> Result<u64>;

    /// # Safety
    /// The producer has transferred ownership to EXTERNAL in GENERAL and
    /// submitted a signal for this value on the permanently imported fence.
    unsafe fn publish(&mut self, ready: u64) -> Result<()>;
}

/// A read lease. Retain this through the last draw of the corresponding tile.
pub struct Win32Frame {
    pub(crate) target: Arc<dyn Win32Target>,
    pub(crate) epoch: u64,
    pub(crate) imported: bool,
}

impl Win32Frame {
    pub fn target<T: Win32Target>(&self) -> Option<&T> {
        (&*self.target as &dyn Any).downcast_ref()
    }
}

impl std::fmt::Debug for Win32Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Win32Frame").finish_non_exhaustive()
    }
}
