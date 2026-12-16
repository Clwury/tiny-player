//! Linux external BGRA textures. All imports and ownership transfers run on the
//! producer's render worker. Painting only needs the existing polychrome pipeline.
use super::*;
use anyhow::ensure;
use ash::{ext, khr, vk};
use std::{
    any::Any,
    os::fd::{AsRawFd, IntoRawFd, OwnedFd},
    sync::atomic::AtomicU64,
    time::Instant,
};
use wgpu::hal::{self, api::Vulkan};

pub(super) fn next_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

const EXTENSIONS: [&std::ffi::CStr; 4] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    khr::external_semaphore_fd::NAME,
];

/// One single-plane DRM ARGB8888 image and one permanent OPAQUE_FD timeline.
pub struct DmaBufDescriptor {
    pub memory: OwnedFd,
    pub timeline: OwnedFd,
    pub uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub pitch: u64,
    pub offset: u64,
    /// Keeps the exporting allocation alive through the final queue submission.
    pub owner: Arc<dyn Any + Send + Sync>,
}

#[derive(Clone)]
pub struct DmaBufImporter {
    state: Arc<Mutex<AtlasState<WgpuAtlasTextures>>>,
    epoch: u64,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    reclaim: Arc<Mutex<ReclaimPollState>>,
}

impl WgpuAtlas {
    pub fn dma_buf_importer(&self) -> DmaBufImporter {
        let state = self.state.lock();
        DmaBufImporter {
            state: self.state.clone(),
            epoch: state.backend.epoch,
            device: state.backend.device.clone(),
            queue: state.backend.queue.clone(),
            reclaim: state.backend.video_reclaim.clone(),
        }
    }
}

impl DmaBufImporter {
    pub(crate) fn open_device(
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> Option<(wgpu::Device, wgpu::Queue)> {
        // Keep wgpu's usual feature chain, queue selection and limits. Request
        // the FD semaphore extension only on drivers supporting the full path.
        unsafe {
            let vk_adapter = adapter.as_hal::<Vulkan>()?;
            let caps = vk_adapter.physical_device_capabilities();
            if !EXTENSIONS.iter().all(|name| caps.supports_extension(name)) {
                return None;
            }
            let opened = vk_adapter
                .open_with_callback(
                    desc.required_features,
                    &desc.required_limits,
                    &desc.memory_hints,
                    Some(Box::new(|args| {
                        if !args.extensions.contains(&khr::external_semaphore_fd::NAME) {
                            args.extensions.push(khr::external_semaphore_fd::NAME);
                        }
                    })),
                )
                .ok()?;
            drop(vk_adapter);
            adapter.create_device_from_hal::<Vulkan>(opened, desc).ok()
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Import once, after the producer's first render has been submitted.
    ///
    /// # Safety
    /// The FDs must describe the specified image and timeline on this GPU. The
    /// producer must hand off the image in GENERAL to EXTERNAL at `ready` and
    /// may not reuse it until a subsequent release.
    pub unsafe fn import(&self, desc: DmaBufDescriptor, ready: u64) -> Result<DmaBufTexture> {
        let mut pending = unsafe { self.begin_import(desc, ready)? };
        pending
            .finish(IMPORT_TIMEOUT)?
            .context("initial DMA-BUF acquisition timed out")
    }

    /// Submit the acquire without waiting for the producer or window queue.
    ///
    /// # Safety
    /// The same image, timeline and exclusive handoff contract as [Self::import]
    /// applies until the pending import or its resulting texture is retired.
    pub unsafe fn begin_import(
        &self,
        desc: DmaBufDescriptor,
        ready: u64,
    ) -> Result<PendingDmaBufTexture> {
        let limit = self.device.limits().max_texture_dimension_2d;
        ensure!(
            (1..=limit).contains(&desc.width) && (1..=limit).contains(&desc.height),
            "DMA-BUF dimensions exceed device limits"
        );
        let size = wgpu::Extent3d {
            width: desc.width,
            height: desc.height,
            depth_or_array_layers: 1,
        };
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let (image, sync) = unsafe {
            let gpu = self
                .device
                .as_hal::<Vulkan>()
                .context("window does not use Vulkan")?;
            ensure!(
                EXTENSIONS
                    .iter()
                    .all(|name| gpu.enabled_device_extensions().contains(name)),
                "missing Vulkan DMA-BUF or semaphore FD extension"
            );
            let instance = gpu.shared_instance().raw_instance();
            let physical = gpu.raw_physical_device();
            let mut ids = vk::PhysicalDeviceIDProperties::default();
            instance.get_physical_device_properties2(
                physical,
                &mut vk::PhysicalDeviceProperties2::default().push_next(&mut ids),
            );
            ensure!(
                ids.device_uuid == desc.uuid && ids.device_uuid != [0; 16],
                "video and window GPU UUIDs differ"
            );
            ensure!(
                ids.driver_uuid == desc.driver_uuid,
                "video and window Vulkan drivers differ"
            );
            check_modifier(instance, physical, desc.modifier)?;
            // wgpu may turn timeline semaphores off for specific drivers even
            // when the device advertises the extension. Check the actual HAL.
            use wgpu::hal::Device as _;
            let fence = gpu.create_fence()?;
            let enabled = matches!(fence, hal::vulkan::Fence::TimelineSemaphore(_));
            gpu.destroy_fence(fence);
            ensure!(enabled, "wgpu disabled Vulkan timeline semaphores");
            let mut kind =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            let mut properties = vk::ExternalSemaphoreProperties::default();
            instance.get_physical_device_external_semaphore_properties(
                physical,
                &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD)
                    .push_next(&mut kind),
                &mut properties,
            );
            ensure!(
                properties
                    .external_semaphore_features
                    .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE),
                "timeline OPAQUE_FD import unsupported"
            );
            let raw = gpu.raw_device();
            let mut timeline =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            let semaphore = raw.create_semaphore(
                &vk::SemaphoreCreateInfo::default().push_next(&mut timeline),
                None,
            )?;
            let sync = Arc::new(Timeline {
                raw: raw.clone(),
                semaphore,
                family: gpu.queue_family_index(),
                _owner: desc.owner,
                device: self.device.clone(),
            });
            khr::external_semaphore_fd::Device::new(instance, raw).import_semaphore_fd(
                &vk::ImportSemaphoreFdInfoKHR::default()
                    .semaphore(semaphore)
                    .handle_type(vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD)
                    .fd(desc.timeline.as_raw_fd()),
            )?;
            let _ = desc.timeline.into_raw_fd(); // Vulkan consumed it on success.
            let image = gpu.texture_from_dmabuf_fd(
                desc.memory,
                &hal::TextureDescriptor {
                    label: Some("DMA-BUF video"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUses::RESOURCE,
                    memory_flags: hal::MemoryFlags::empty(),
                    view_formats: vec![],
                    texture_binding_view_dimension: None,
                },
                desc.modifier,
                desc.pitch,
                desc.offset,
            )?;
            (image, sync)
        };
        let raw_image = unsafe { image.raw_handle() };
        let submission = match self.transfer(&sync, raw_image, ready, true) {
            Ok(submission) => submission,
            Err(error) => {
                self.retire_image(image, sync);
                return Err(error);
            }
        };
        Ok(PendingDmaBufTexture {
            importer: self.clone(),
            sync,
            image: Some(image),
            size,
            submission,
            started: Instant::now(),
        })
    }

    fn retire_image(&self, image: hal::vulkan::Texture, sync: Arc<Timeline>) {
        self.retire(move || unsafe {
            use wgpu::hal::Device as _;
            if let Some(device) = sync.device.as_hal::<Vulkan>() {
                device.destroy_texture(image);
            }
        });
    }

    fn register(
        &self,
        image: hal::vulkan::Texture,
        size: wgpu::Extent3d,
        sync: Arc<Timeline>,
    ) -> Result<DmaBufTexture> {
        let raw_image = unsafe { image.raw_handle() };
        // The exact acquire submission has completed. Both the RESOURCE
        // layout and the producer's writes are now valid at wrap time.
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let texture = unsafe {
            self.device.create_texture_from_hal::<Vulkan>(
                image,
                &wgpu::TextureDescriptor {
                    label: Some("DMA-BUF video"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                },
                wgpu::TextureUses::RESOURCE,
                true,
            )
        };
        let tile_size = gpui::size(
            DevicePixels(size.width as i32),
            DevicePixels(size.height as i32),
        );
        let mut state = self.state.lock();
        ensure!(state.backend.epoch == self.epoch, "window device changed");
        let tile = state
            .backend
            .push_texture(
                tile_size,
                AtlasTextureKind::Polychrome,
                true,
                true,
                Some(texture.clone()),
            )
            .allocate(tile_size)
            .context("cannot allocate dedicated DMA-BUF tile")?;
        Ok(DmaBufTexture {
            importer: self.clone(),
            tile,
            raw_image,
            texture,
            sync,
        })
    }

    fn retire(&self, release: impl FnOnce() + Send + 'static) {
        // The last scene may be dropped after the window stops drawing.
        // Keep a separate poll alive until the queue callback has retired
        // raw resources, even if the UI atlas has already been destroyed.
        self.queue.on_submitted_work_done(release);
        if let Ok(wgpu::PollStatus::Poll) = self.device.poll(wgpu::PollType::Poll) {
            WgpuAtlas::schedule_reclaim_poll_with(
                self.device.clone(),
                self.queue.clone(),
                self.reclaim.clone(),
            );
        }
    }

    fn transfer(
        &self,
        sync: &Timeline,
        image: vk::Image,
        value: u64,
        acquire: bool,
    ) -> Result<wgpu::SubmissionIndex> {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            );
        let barrier = if acquire {
            barrier
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .dst_queue_family_index(sync.family)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
        } else {
            barrier
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(sync.family)
                .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .src_access_mask(vk::AccessFlags::SHADER_READ)
        };
        // Standalone command buffers keep the wgpu tracker in RESOURCE between
        // handoffs. No scene can reference this slot during a transfer.
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|encoder| {
                sync.raw.cmd_pipeline_barrier(
                    encoder.unwrap().raw_handle(),
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier],
                );
            });
        }
        let command = encoder.finish();
        // HAL semaphores apply to the next submit on this shared queue. A
        // racing UI submit may pick them up, so stage waits BEFORE the acquire
        // and signals only AFTER submitting the release. FIFO preserves both
        // dependencies even if that intervening submit belongs to another window.
        if acquire {
            unsafe { self.queue.as_hal::<Vulkan>().unwrap() }.add_wait_semaphore(
                sync.semaphore,
                Some(value),
                vk::PipelineStageFlags::TOP_OF_PIPE,
            );
            self.queue
                .submit([command])
                .context("DMA-BUF acquire submit failed")
                .inspect_err(|_| {
                    unsafe { self.queue.as_hal::<Vulkan>().unwrap() }
                        .remove_wait_semaphore(sync.semaphore);
                })
        } else {
            self.queue
                .submit([command])
                .context("DMA-BUF release submit failed")?;
            unsafe { self.queue.as_hal::<Vulkan>().unwrap() }
                .add_signal_semaphore(sync.semaphore, Some(value));
            self.queue
                .submit([])
                .context("DMA-BUF signal submit failed")
                .inspect_err(|_| {
                    unsafe { self.queue.as_hal::<Vulkan>().unwrap() }
                        .remove_signal_semaphore(sync.semaphore);
                })
        }
    }
}

unsafe fn check_modifier(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    modifier: u64,
) -> Result<()> {
    let format = vk::Format::B8G8R8A8_UNORM;
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    unsafe {
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut list),
        );
    }
    let mut props = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        list.drm_format_modifier_count as usize
    ];
    let mut list = list.drm_format_modifier_properties(&mut props);
    unsafe {
        instance.get_physical_device_format_properties2(
            physical,
            format,
            &mut vk::FormatProperties2::default().push_next(&mut list),
        );
    }
    let flags =
        vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    ensure!(
        props.iter().any(|p| p.drm_format_modifier == modifier
            && p.drm_format_modifier_plane_count == 1
            && p.drm_format_modifier_tiling_features.contains(flags)),
        "unsupported single-plane BGRA modifier {modifier:#x}"
    );
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::SAMPLED)
        .push_next(&mut drm)
        .push_next(&mut external);
    let mut capabilities = vk::ExternalImageFormatProperties::default();
    unsafe {
        instance.get_physical_device_image_format_properties2(
            physical,
            &info,
            &mut vk::ImageFormatProperties2::default().push_next(&mut capabilities),
        )?;
    }
    ensure!(
        capabilities
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE),
        "BGRA modifier cannot import DMA-BUF"
    );
    Ok(())
}

struct Timeline {
    raw: ash::Device,
    semaphore: vk::Semaphore,
    family: u32,
    _owner: Arc<dyn Any + Send + Sync>,
    device: Arc<wgpu::Device>,
}

impl Drop for Timeline {
    fn drop(&mut self) {
        unsafe { self.raw.destroy_semaphore(self.semaphore, None) }
    }
}

const IMPORT_TIMEOUT: Duration = Duration::from_secs(5);

/// Owns the raw image until the first EXTERNAL acquire has completed.
/// No atlas tile exists while this handoff is in flight.
pub struct PendingDmaBufTexture {
    importer: DmaBufImporter,
    sync: Arc<Timeline>,
    image: Option<hal::vulkan::Texture>,
    size: wgpu::Extent3d,
    submission: wgpu::SubmissionIndex,
    started: Instant,
}

impl PendingDmaBufTexture {
    /// Poll the initial acquire without waiting for any GPU work. Stop polling
    /// after the first texture or error. Dropping at any time is safe.
    pub fn try_finish(&mut self) -> Result<Option<DmaBufTexture>> {
        self.finish(Duration::ZERO)
    }

    fn finish(&mut self, timeout: Duration) -> Result<Option<DmaBufTexture>> {
        // PollType::Poll alone cannot tell whether this particular barrier
        // has completed when other windows keep submitting to the queue.
        match self.importer.device.poll(wgpu::PollType::Wait {
            submission_index: Some(self.submission.clone()),
            timeout: Some(timeout),
        }) {
            Err(wgpu::PollError::Timeout) if self.started.elapsed() < IMPORT_TIMEOUT => {
                return Ok(None);
            }
            result => {
                result.context("initial DMA-BUF acquisition failed")?;
            }
        }
        let image = self
            .image
            .take()
            .context("DMA-BUF import already consumed")?;
        self.importer
            .register(image, self.size, self.sync.clone())
            .map(Some)
    }
}

impl Drop for PendingDmaBufTexture {
    fn drop(&mut self) {
        // Cancellation and timeout do not cancel a submitted barrier.
        if let Some(image) = self.image.take() {
            self.importer.retire_image(image, self.sync.clone());
        }
    }
}

/// Imported once per pool slot. Only an exclusive owner can hand it back.
pub struct DmaBufTexture {
    importer: DmaBufImporter,
    tile: AtlasTile,
    raw_image: vk::Image,
    texture: wgpu::Texture,
    sync: Arc<Timeline>,
}

impl DmaBufTexture {
    pub fn tile(&self) -> AtlasTile {
        self.tile
    }
    pub fn epoch(&self) -> u64 {
        self.importer.epoch
    }

    /// # Safety
    /// The producer must have submitted a matching handoff at this value.
    pub unsafe fn acquire(&mut self, ready: u64) -> Result<()> {
        self.importer
            .transfer(&self.sync, self.raw_image, ready, true)?;
        Ok(())
    }

    /// # Safety
    /// Every scene referencing this texture must have been submitted or retired.
    pub unsafe fn release(&mut self, done: u64) -> Result<()> {
        self.importer
            .transfer(&self.sync, self.raw_image, done, false)?;
        Ok(())
    }
}

impl Drop for DmaBufTexture {
    fn drop(&mut self) {
        {
            let mut state = self.importer.state.lock();
            if state.backend.epoch == self.importer.epoch {
                state.backend.remove(self.tile);
            }
        }
        // Raw barriers and external semaphores aren't tracked by wgpu.
        let pending = (self.texture.clone(), self.sync.clone());
        self.importer.retire(move || drop(pending));
    }
}
