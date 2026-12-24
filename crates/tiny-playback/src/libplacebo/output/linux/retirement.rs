//! Only the producer's semaphore needs explicit retirement. libplacebo retains
//! submitted textures, and each consumer owns its imported semaphore and Export.
use std::collections::VecDeque;

use super::*;

// Enough for two complete size changes even if no slot has finished yet.
const MAX_PENDING: usize = 2 * MAX_SLOTS;

#[derive(Default)]
pub(in super::super) struct Retirement {
    pending: VecDeque<Timeline>,
}

impl Retirement {
    pub(in super::super) fn enqueue(&mut self, slots: Vec<Slot>) {
        // Drop the pool's texture and target references now. A scene or an
        // unfinished import can still own them, independently of this queue.
        self.pending
            .extend(slots.into_iter().map(|slot| slot.timeline));
    }

    pub(in super::super) fn poll(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let count = self.pending.len();
        let waits = collect(&mut self.pending, |timeline| timeline.retire(0));
        tracing::debug!(
            count,
            pending = self.pending.len(),
            waits,
            "polled retired DMA-BUF timelines"
        );
    }

    pub(in super::super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

fn collect<T>(pending: &mut VecDeque<T>, mut complete: impl FnMut(&mut T) -> bool) -> usize {
    // Separate queues may complete out of order. After polling all slots,
    // Drop waits for only the oldest excess handoffs under pressure.
    pending.retain_mut(|item| !complete(item));
    let waits = pending.len().saturating_sub(MAX_PENDING);
    pending.drain(..waits);
    waits
}

pub(super) struct Timeline {
    context: Arc<VulkanContext>,
    wait: ffi::PFN_vkWaitSemaphores,
    pub(super) handle: ffi::VkSemaphore,
    // Odd only after a successful hold. Zero and even values cover aborted
    // writes, including a release whose wait libplacebo has not submitted yet.
    pub(super) value: u64,
}

impl Timeline {
    pub(super) fn new(context: Arc<VulkanContext>, handle: ffi::VkSemaphore) -> Self {
        Self {
            wait: wait_proc(&context),
            context,
            handle,
            value: 0,
        }
    }

    pub(super) fn next_value(&self) -> Result<u64> {
        self.value.checked_add(1).context("timeline overflow")
    }

    fn retire(&mut self, timeout: u64) -> bool {
        let device = unsafe { &*self.context.vulkan };
        let status = handoff_status(self.value, timeout, || {
            let wait = self.wait?;
            let info = ffi::VkSemaphoreWaitInfo {
                sType: ffi::VkStructureType_VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
                pNext: ptr::null(),
                flags: 0,
                semaphoreCount: 1,
                pSemaphores: &self.handle,
                pValues: &self.value,
            };
            Some(unsafe { wait(device.device, &info, timeout) })
        });
        match status {
            Handoff::Complete => {}
            Handoff::Pending => return false,
            Handoff::Unknown(result) => {
                tracing::debug!(?result, value = self.value, "draining DMA-BUF producer");
                unsafe { ffi::pl_gpu_finish(device.gpu) };
            }
        }
        unsafe { ffi::pl_vulkan_sem_destroy(device.gpu, &mut self.handle) };
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Handoff {
    Complete,
    Pending,
    Unknown(Option<ffi::VkResult>),
}

fn handoff_status(
    value: u64,
    timeout: u64,
    wait: impl FnOnce() -> Option<ffi::VkResult>,
) -> Handoff {
    // pl_vulkan_hold_ex consumes the release dependency and submits an
    // ALL_COMMANDS signal after the final ownership barrier. No later
    // producer batch can use a removed slot. pl_tex_poll is invalid on
    // held images, so query that signal directly on the producer device.
    if value.is_multiple_of(2) {
        return Handoff::Unknown(None);
    }
    match wait() {
        Some(ffi::VkResult_VK_SUCCESS) => Handoff::Complete,
        Some(ffi::VkResult_VK_TIMEOUT) if timeout == 0 => Handoff::Pending,
        result => Handoff::Unknown(result),
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        // pl_vulkan_sem_destroy clears the handle on successful retirement.
        if !self.handle.is_null() {
            self.retire(u64::MAX);
        }
    }
}

fn wait_proc(context: &VulkanContext) -> ffi::PFN_vkWaitSemaphores {
    // Use the same device dispatch as libplacebo, including imported FFmpeg
    // devices that expose the extension spelling of the Vulkan 1.2 command.
    unsafe {
        let vk = &*context.vulkan;
        let proc = vk.get_proc_addr?(vk.instance, c"vkGetDeviceProcAddr".as_ptr());
        let get = mem::transmute::<ffi::PFN_vkVoidFunction, ffi::PFN_vkGetDeviceProcAddr>(proc)?;
        let wait = get(vk.device, c"vkWaitSemaphores".as_ptr())
            .or_else(|| get(vk.device, c"vkWaitSemaphoresKHR".as_ptr()));
        mem::transmute::<ffi::PFN_vkVoidFunction, ffi::PFN_vkWaitSemaphores>(wait)
    }
}

#[cfg(test)]
mod tests;
