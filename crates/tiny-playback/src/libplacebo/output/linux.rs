//! Export libplacebo BGRA8 storage and a timeline as file descriptors.
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd};

use anyhow::ensure;

use super::*;
use crate::{DmaBufDescriptor, DmaBufFrame, DmaBufOutput, DmaBufTarget};

// The Vulkan backend is thread safe. The context owns the FFmpeg device ref
// used by the queue lock callbacks. Only the final drop destroys the wrapper.
unsafe impl Send for VulkanContext {}
unsafe impl Sync for VulkanContext {}

fn driver_uuid(context: &VulkanContext) -> Result<[u8; 16]> {
    use crate::ffmpeg_vulkan as vk;
    // Use the producer's own loader. The same GPU can be exposed by several
    // drivers, whose OPAQUE_FD representations may be incompatible.
    unsafe {
        let device = &*context.vulkan;
        let get_proc = device.get_proc_addr.context("missing Vulkan loader")?;
        let proc = get_proc(device.instance, c"vkGetPhysicalDeviceProperties2".as_ptr())
            .context("missing Vulkan properties query")?;
        let get_properties: vk::PFN_vkGetPhysicalDeviceProperties2 = Some(mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(_, _),
        >(proc));
        let mut ids: vk::VkPhysicalDeviceIDProperties = mem::zeroed();
        ids.sType = vk::VkStructureType_VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        let mut props: vk::VkPhysicalDeviceProperties2 = mem::zeroed();
        props.sType = vk::VkStructureType_VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        props.pNext = (&raw mut ids).cast();
        get_properties.context("missing Vulkan device properties")?(
            device.phys_device.cast(),
            &mut props,
        );
        ensure!(ids.driverUUID != [0; 16], "missing Vulkan driver UUID");
        Ok(ids.driverUUID)
    }
}

struct Export {
    context: Arc<VulkanContext>,
    texture: ffi::pl_tex,
}

// Only the render worker touches the image. Consumers hold an opaque lifetime
// reference; the last one can destroy the texture on another thread.
unsafe impl Send for Export {}
unsafe impl Sync for Export {}

impl Drop for Export {
    fn drop(&mut self) {
        unsafe { ffi::pl_tex_destroy((*self.context.vulkan).gpu, &mut self.texture) };
    }
}

pub(super) struct Slot {
    export: Arc<Export>,
    semaphore: ffi::VkSemaphore,
    fd: Option<OwnedFd>,
    target: Option<Arc<dyn DmaBufTarget>>,
    ready: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.fd.take();
        unsafe {
            let gpu = (*self.export.context.vulkan).gpu;
            // A release wait can still be referenced by libplacebo commands.
            // Drain on retirement, never on the normal reuse path.
            ffi::pl_gpu_finish(gpu);
            ffi::pl_vulkan_sem_destroy(gpu, &mut self.semaphore);
        }
    }
}

impl Slot {
    pub(super) fn available(&mut self) -> bool {
        self.target
            .as_mut()
            .is_some_and(|target| Arc::get_mut(target).is_some())
    }

    pub(super) fn allocation_bytes(&self) -> usize {
        // The slot retains the exported texture and its immutable descriptor.
        unsafe { (*self.texture()).shared_mem.size }
    }

    pub(super) fn texture(&self) -> ffi::pl_tex {
        self.export.texture
    }

    pub(super) fn new(
        mapper: &LibplaceboToneMapper,
        size: RenderSize,
        _output: &dyn DmaBufOutput,
    ) -> Result<Self> {
        unsafe {
            let gpu = &*mapper.gpu;
            ensure!(
                gpu.limits.thread_safe
                    && gpu.export_caps.tex & u64::from(ffi::pl_handle_type_PL_HANDLE_DMA_BUF) != 0
                    && gpu.export_caps.sync & u64::from(ffi::pl_handle_type_PL_HANDLE_FD) != 0,
                "Vulkan device lacks DMA-BUF/timeline export"
            );
            let mut params = mem::zeroed::<ffi::pl_tex_params>();
            params.w = i32::try_from(size.width)?;
            params.h = i32::try_from(size.height)?;
            params.format = mapper
                .find_named_format("bgra8")?
                .context("missing bgra8")?;
            let format = &*params.format;
            let required =
                ffi::pl_fmt_caps_PL_FMT_CAP_RENDERABLE | ffi::pl_fmt_caps_PL_FMT_CAP_SAMPLEABLE;
            ensure!(
                format.num_modifiers > 0 && !format.emulated && format.caps & required == required,
                "BGRA8 has no exportable renderable modifier"
            );
            params.renderable = true;
            params.sampleable = true;
            // A compute pass can write the final pixels directly. Some
            // exportable modifiers only support a render attachment.
            params.storable = format.caps & ffi::pl_fmt_caps_PL_FMT_CAP_STORABLE != 0;
            params.export_handle = ffi::pl_handle_type_PL_HANDLE_DMA_BUF;
            let mut texture = ffi::pl_tex_create(mapper.gpu, &params);
            if texture.is_null() && params.storable {
                params.storable = false;
                texture = ffi::pl_tex_create(mapper.gpu, &params);
            }
            ensure!(!texture.is_null(), "cannot export BGRA8 DMA-BUF");
            let export = Arc::new(Export {
                context: mapper._context.clone(),
                texture,
            });
            let mut handle = ffi::pl_handle { fd: -1 };
            let mut params = mem::zeroed::<ffi::pl_vulkan_sem_params>();
            params.type_ = ffi::VkSemaphoreType_VK_SEMAPHORE_TYPE_TIMELINE;
            params.export_handle = ffi::pl_handle_type_PL_HANDLE_FD;
            params.out_handle = &mut handle;
            let mut semaphore = ffi::pl_vulkan_sem_create(mapper.gpu, &params);
            ensure!(!semaphore.is_null(), "cannot export timeline semaphore");
            if handle.fd < 0 {
                ffi::pl_vulkan_sem_destroy(mapper.gpu, &mut semaphore);
                return Err(anyhow!("invalid timeline FD"));
            }
            Ok(Self {
                export,
                semaphore,
                fd: Some(OwnedFd::from_raw_fd(handle.fd)),
                target: None,
                ready: 0,
            })
        }
    }

    pub(super) fn begin(&mut self, gpu: ffi::pl_gpu) -> Result<()> {
        if let Some(target) = &mut self.target {
            let done = self.ready.checked_add(1).context("timeline overflow")?;
            // A stale render, a paused frame and replayed scenes all hold leases.
            // Exclusive access proves no future submit can read this content.
            Arc::get_mut(target)
                .context("DMA-BUF still leased")?
                .release(done)?;
            let release = ffi::pl_vulkan_release_params {
                tex: self.export.texture,
                layout: GENERAL,
                qf: EXTERNAL,
                semaphore: ffi::pl_vulkan_sem {
                    sem: self.semaphore,
                    value: done,
                },
            };
            unsafe { ffi::pl_vulkan_release_ex(gpu, &release) };
        }
        Ok(())
    }

    pub(super) fn present(
        &mut self,
        gpu: ffi::pl_gpu,
        size: RenderSize,
        output: &dyn DmaBufOutput,
        timing: &mut RenderTiming,
    ) -> Result<DmaBufFrame> {
        self.ready = if self.ready == 0 {
            1
        } else {
            self.ready.checked_add(2).context("timeline overflow")?
        };
        let hold = ffi::pl_vulkan_hold_params {
            tex: self.export.texture,
            layout: GENERAL,
            out_layout: ptr::null_mut(),
            qf: EXTERNAL,
            semaphore: ffi::pl_vulkan_sem {
                sem: self.semaphore,
                value: self.ready,
            },
        };
        timing.enter(Stage::VulkanHold);
        ensure!(
            unsafe { ffi::pl_vulkan_hold_ex(gpu, &hold) },
            "DMA-BUF handoff failed"
        );
        if let Some(target) = &mut self.target {
            timing.enter(Stage::OutputAcquire);
            Arc::get_mut(target)
                .context("DMA-BUF still leased")?
                .acquire(self.ready)?;
            return Ok(DmaBufFrame {
                target: target.clone(),
                size,
                epoch: output.epoch(),
                imported: false,
            });
        }

        timing.enter(Stage::OutputImport);
        let shared = unsafe { &(*self.export.texture).shared_mem };
        let fd = unsafe { shared.handle.fd };
        ensure!(fd >= 0, "invalid DMA-BUF file descriptor");
        dmabuf::validate_plane(
            shared,
            usize::try_from(size.width)?
                .checked_mul(4)
                .context("row overflow")?,
            size.height,
        )?;
        let desc = DmaBufDescriptor {
            size,
            uuid: unsafe { (*gpu).uuid },
            driver_uuid: driver_uuid(&self.export.context)?,
            memory: unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?,
            modifier: shared.drm_format_mod,
            pitch: shared.stride_w as u64,
            offset: shared.offset as u64,
            timeline: self.fd.take().context("missing timeline FD")?,
            owner: self.export.clone(),
        };
        let target = unsafe { output.import(desc, self.ready)? };
        tracing::debug!(
            ?size,
            modifier = shared.drm_format_mod,
            pitch = shared.stride_w,
            "imported DMA-BUF video output slot"
        );
        self.target = Some(target.clone());
        Ok(DmaBufFrame {
            target,
            size,
            epoch: output.epoch(),
            imported: true,
        })
    }
}
