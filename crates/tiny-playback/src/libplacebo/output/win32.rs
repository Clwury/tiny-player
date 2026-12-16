//! Import consumer-owned NT handles into the exact VkDevice used by libplacebo.
//! Vulkan borrows these handles during import. OwnedHandle closes them on both
//! success and failure, while the D3D11 registration owns the underlying objects.
use std::{ffi::CStr, os::windows::io::AsRawHandle};

use anyhow::ensure;
use ash::{
    khr,
    vk::{self, Handle},
};

use super::*;
use crate::{Win32Allocation, Win32Target};

const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const MEMORY: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE;
// VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_FENCE_BIT aliases D3D12_FENCE_BIT.
const FENCE: vk::ExternalSemaphoreHandleTypeFlags =
    vk::ExternalSemaphoreHandleTypeFlags::D3D12_FENCE;

fn usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED
}

fn check_extensions(context: &VulkanContext) -> Result<()> {
    // Imported devices can have an empty pl_vulkan extension list. FFmpeg
    // retains the enabled list along with its AVHWDeviceContext reference.
    let (names, count) = if let Some(decode) = &context._decode {
        (decode.extensions as *const *const i8, decode.num_extensions)
    } else {
        let vk = unsafe { &*context.vulkan };
        (vk.extensions, vk.num_extensions)
    };
    ensure!(
        count > 0 && !names.is_null(),
        "missing Vulkan device extensions"
    );
    let enabled = unsafe { std::slice::from_raw_parts(names, count as usize) };
    for name in [
        khr::external_memory_win32::NAME,
        khr::external_semaphore_win32::NAME,
    ] {
        ensure!(
            enabled
                .iter()
                .any(|&ptr| !ptr.is_null() && unsafe { CStr::from_ptr(ptr) } == name),
            "Vulkan extension {name:?} not enabled"
        );
    }
    Ok(())
}

fn check_import(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    size: RenderSize,
) -> Result<[u8; 8]> {
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
    ensure!(
        id.device_luid_valid != 0,
        "Vulkan adapter has no valid LUID"
    );

    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(MEMORY);
    let format = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(FORMAT)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage())
        .push_next(&mut external);
    let mut caps = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut caps);
    unsafe { instance.get_physical_device_image_format_properties2(physical, &format, &mut props) }
        .context("query D3D11 BGRA8 import")?;
    let limit = props.image_format_properties.max_extent;
    ensure!(
        size.width <= limit.width
            && size.height <= limit.height
            && caps
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE),
        "D3D11 BGRA8 render target import unsupported"
    );

    let mut timeline =
        vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(FENCE)
        .push_next(&mut timeline);
    let mut props = vk::ExternalSemaphoreProperties::default();
    unsafe {
        instance.get_physical_device_external_semaphore_properties(physical, &info, &mut props)
    };
    ensure!(
        props
            .external_semaphore_features
            .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE),
        "D3D11 timeline semaphore import unsupported"
    );
    Ok(id.device_luid)
}

pub(super) struct Slot {
    gpu: ffi::pl_gpu,
    // ash only owns dispatch tables. The mapper clears its slots before
    // destroying the libplacebo wrapper and releasing the FFmpeg device.
    device: Box<ash::Device>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    semaphore: vk::Semaphore,
    texture: ffi::pl_tex,
    target: Arc<dyn Win32Target>,
    ready: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        unsafe {
            if !self.texture.is_null() {
                ffi::pl_tex_destroy(self.gpu, &mut self.texture);
                // Only on retirement. A pending queue submission may still
                // refer to the wrapped image or the imported semaphore.
                ffi::pl_gpu_finish(self.gpu);
            }
            self.device.destroy_semaphore(self.semaphore, None);
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

impl Slot {
    pub(super) fn new(
        mapper: &LibplaceboToneMapper,
        size: RenderSize,
        output: &dyn Output,
    ) -> Result<Self> {
        check_extensions(&mapper._context)?;
        let pl = unsafe { &*mapper._context.vulkan };
        let get_proc = pl.get_proc_addr.context("missing Vulkan loader")?;
        // Bindgen and ash use different opaque handle types for the same
        // Vulkan entry point. No second loader or device is created.
        let instance = unsafe {
            let loader = ash::StaticFn {
                get_instance_proc_addr: mem::transmute::<
                    unsafe extern "C" fn(ffi::VkInstance, *const i8) -> ffi::PFN_vkVoidFunction,
                    vk::PFN_vkGetInstanceProcAddr,
                >(get_proc),
            };
            ash::Instance::load(&loader, vk::Instance::from_raw(pl.instance as u64))
        };
        let physical = vk::PhysicalDevice::from_raw(pl.phys_device as u64);
        let luid = check_import(&instance, physical, size)?;
        let handle = vk::Device::from_raw(pl.device as u64);
        for name in [
            c"vkGetMemoryWin32HandlePropertiesKHR",
            c"vkImportSemaphoreWin32HandleKHR",
        ] {
            ensure!(
                unsafe { instance.get_device_proc_addr(handle, name.as_ptr()) }.is_some(),
                "missing Vulkan entry point {name:?}"
            );
        }
        let device = unsafe { ash::Device::load(instance.fp_v1_0(), handle) };
        let Win32Allocation {
            texture,
            fence,
            target,
        } = output.allocate(size, luid)?;
        let mut slot = Self {
            gpu: mapper.gpu,
            device: Box::new(device),
            image: vk::Image::null(),
            memory: vk::DeviceMemory::null(),
            semaphore: vk::Semaphore::null(),
            texture: ptr::null(),
            target,
            ready: 0,
        };
        // pl_vulkan_wrap requires concurrent access by all active families.
        let mut queues = Vec::new();
        for queue in [pl.queue_graphics, pl.queue_compute, pl.queue_transfer] {
            if queue.count > 0 && !queues.contains(&queue.index) {
                queues.push(queue.index);
            }
        }
        ensure!(!queues.is_empty(), "missing Vulkan queues");
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(MEMORY);
        let mut info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage())
            .push_next(&mut external);
        if queues.len() > 1 {
            info = info
                .sharing_mode(vk::SharingMode::CONCURRENT)
                .queue_family_indices(&queues);
        }
        unsafe {
            slot.image = slot
                .device
                .create_image(&info, None)
                .context("create external VkImage")?;
            let requirements = slot.device.get_image_memory_requirements(slot.image);
            let memory = khr::external_memory_win32::Device::new(&instance, &slot.device);
            let mut props = vk::MemoryWin32HandlePropertiesKHR::default();
            let handle = texture.as_raw_handle() as vk::HANDLE;
            memory
                .get_memory_win32_handle_properties(MEMORY, handle, &mut props)
                .context("query D3D11 memory types")?;
            let bits = requirements.memory_type_bits & props.memory_type_bits;
            ensure!(bits != 0, "no compatible D3D11 texture memory type");
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(slot.image);
            let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
                .handle_type(MEMORY)
                .handle(handle);
            let allocation = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(bits.trailing_zeros())
                .push_next(&mut dedicated)
                .push_next(&mut import);
            slot.memory = slot
                .device
                .allocate_memory(&allocation, None)
                .context("import D3D11 texture")?;
            slot.device
                .bind_image_memory(slot.image, slot.memory, 0)
                .context("bind shared image")?;

            let mut timeline =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            let create = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
            slot.semaphore = slot
                .device
                .create_semaphore(&create, None)
                .context("create timeline semaphore")?;
            let semaphore = khr::external_semaphore_win32::Device::new(&instance, &slot.device);
            let import = vk::ImportSemaphoreWin32HandleInfoKHR::default()
                .semaphore(slot.semaphore)
                .handle_type(FENCE)
                .handle(fence.as_raw_handle() as vk::HANDLE);
            semaphore
                .import_semaphore_win32_handle(&import)
                .context("import D3D11 fence")?;

            let mut wrap = mem::zeroed::<ffi::pl_vulkan_wrap_params>();
            wrap.image = slot.image.as_raw() as ffi::VkImage;
            wrap.width = i32::try_from(size.width)?;
            wrap.height = i32::try_from(size.height)?;
            wrap.format = FORMAT.as_raw() as ffi::VkFormat;
            wrap.usage = usage().as_raw();
            slot.texture = ffi::pl_vulkan_wrap(mapper.gpu, &wrap);
            ensure!(!slot.texture.is_null(), "cannot wrap shared D3D11 image");
        }
        Ok(slot)
    }

    pub(super) fn available(&mut self) -> bool {
        Arc::get_mut(&mut self.target).is_some()
    }

    pub(super) fn texture(&self) -> ffi::pl_tex {
        self.texture
    }

    pub(super) fn begin(&mut self, gpu: ffi::pl_gpu) -> Result<()> {
        let target = Arc::get_mut(&mut self.target).context("D3D11 texture still leased")?;
        let done = target.last_signal()?;
        let ready = next_win32_signal(self.ready, done)?;
        let release = ffi::pl_vulkan_release_params {
            tex: self.texture,
            layout: if self.ready == 0 {
                ffi::VkImageLayout_VK_IMAGE_LAYOUT_UNDEFINED
            } else {
                GENERAL
            },
            qf: EXTERNAL,
            semaphore: ffi::pl_vulkan_sem {
                sem: if done == 0 {
                    ptr::null_mut()
                } else {
                    self.semaphore.as_raw() as ffi::VkSemaphore
                },
                value: done,
            },
        };
        unsafe { ffi::pl_vulkan_release_ex(gpu, &release) };
        self.ready = ready;
        Ok(())
    }

    pub(super) fn present(
        &mut self,
        gpu: ffi::pl_gpu,
        _size: RenderSize,
        output: &dyn Output,
        timing: &mut RenderTiming,
    ) -> Result<Frame> {
        let hold = ffi::pl_vulkan_hold_params {
            tex: self.texture,
            layout: GENERAL,
            out_layout: ptr::null_mut(),
            qf: EXTERNAL,
            semaphore: ffi::pl_vulkan_sem {
                sem: self.semaphore.as_raw() as ffi::VkSemaphore,
                value: self.ready,
            },
        };
        timing.enter(Stage::VulkanHold);
        ensure!(
            unsafe { ffi::pl_vulkan_hold_ex(gpu, &hold) },
            "D3D11 handoff failed"
        );
        timing.enter(Stage::OutputAcquire);
        let target = Arc::get_mut(&mut self.target).context("D3D11 texture still leased")?;
        // SAFETY: hold_ex submitted the GENERAL transition and timeline signal.
        unsafe { target.publish(self.ready)? };
        Ok(Frame {
            target: self.target.clone(),
            epoch: output.epoch(),
            imported: self.ready == 1,
        })
    }
}
