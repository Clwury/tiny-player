//! Dedicated, externally written polychrome textures. Only the window thread
//! touches the immediate context. The allocator can run on a video worker.
use std::{
    any::Any,
    collections::HashMap,
    os::windows::io::{FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use gpui::TileId;
use windows::{
    Win32::{
        Foundation::GENERIC_ALL,
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, ID3D11Device5, ID3D11DeviceContext4,
                ID3D11Fence,
            },
            Dxgi::{
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1,
            },
        },
    },
    core::{Interface, PCWSTR},
};

use super::*;

// Keep shared IDs disjoint from packed atlas indices, even across device loss.
// Cached paint operations referring to a retired device must miss the lookup.
const VIDEO_BASE: u32 = 1 << 31;
static NEXT_ID: AtomicU32 = AtomicU32::new(VIDEO_BASE);
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(super) struct Registry {
    pub(super) device: Option<SharedVideoDevice>,
    context: Option<ID3D11DeviceContext4>,
}

impl Registry {
    pub(super) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Self {
        let context = context.cast().ok();
        let device = context.as_ref().and_then(|_| {
            let device: ID3D11Device5 = device.cast().ok()?;
            let dxgi: IDXGIDevice = device.cast().ok()?;
            let luid = unsafe { dxgi.GetAdapter().ok()?.GetDesc().ok()?.AdapterLuid };
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
            bytes[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
            Some(SharedVideoDevice(Arc::new(Device {
                device,
                luid: bytes,
                epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed),
                views: Mutex::new(HashMap::new()),
            })))
        });
        Self { device, context }
    }
}

struct Device {
    device: ID3D11Device5,
    epoch: u64,
    luid: [u8; 8],
    views: Mutex<HashMap<u32, Arc<View>>>,
}

struct View {
    srv: ID3D11ShaderResourceView,
    fence: ID3D11Fence,
    // Latest submitted signal, including redraws. MAX permanently retires a failed slot.
    last: AtomicU64,
}

/// A snapshot of one window's atlas and D3D11 device.
#[derive(Clone)]
pub struct SharedVideoDevice(Arc<Device>);

impl SharedVideoDevice {
    /// Older devices without shared fence support have no video allocator.
    pub fn from_atlas(atlas: &dyn PlatformAtlas) -> Option<Self> {
        let atlas = (atlas as &dyn Any).downcast_ref::<DirectXAtlas>()?;
        atlas.video.lock().device.clone()
    }

    /// Unique for each window and each recovered device.
    pub fn epoch(&self) -> u64 {
        self.0.epoch
    }

    /// Creates a dedicated BGRA8 texture and a zero-initialized shared fence.
    /// The two owned NT handles are for permanent import by the producer.
    pub fn allocate(
        &self,
        luid: [u8; 8],
        width: u32,
        height: u32,
    ) -> Result<(SharedVideoTexture, OwnedHandle, OwnedHandle)> {
        ensure!(self.0.luid == luid, "D3D11 and Vulkan adapter LUIDs differ");
        ensure!(
            (1..=MAX_ATLAS_SIZE.width.0 as u32).contains(&width)
                && (1..=MAX_ATLAS_SIZE.height.0 as u32).contains(&height),
            "invalid shared texture dimensions"
        );
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED).0 as u32,
            ..Default::default()
        };
        let device = &self.0.device;
        let (view, memory, timeline) = unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.context("missing D3D11 shared texture")?;
            let mut srv = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            let handle = texture.cast::<IDXGIResource1>()?.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                PCWSTR::null(),
            )?;
            let memory = OwnedHandle::from_raw_handle(handle.0);
            let mut fence: Option<ID3D11Fence> = None;
            device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)?;
            let fence = fence.context("missing D3D11 shared fence")?;
            let handle = fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())?;
            let timeline = OwnedHandle::from_raw_handle(handle.0);
            let view = Arc::new(View {
                srv: srv.context("missing D3D11 texture view")?,
                fence,
                last: AtomicU64::new(0),
            });
            (view, memory, timeline)
        };
        let index = NEXT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |i| i.checked_add(1))
            .map_err(|_| anyhow::anyhow!("shared texture IDs exhausted"))?;
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds {
                origin: Point::default(),
                size: Size {
                    width: DevicePixels(width as i32),
                    height: DevicePixels(height as i32),
                },
            },
        };
        self.0.views.lock().insert(index, view.clone());
        Ok((
            SharedVideoTexture {
                device: self.clone(),
                tile,
                view,
            },
            memory,
            timeline,
        ))
    }
}

/// Keep this registration alive through the last scene referencing its tile.
pub struct SharedVideoTexture {
    device: SharedVideoDevice,
    tile: AtlasTile,
    view: Arc<View>,
}

impl SharedVideoTexture {
    /// Returns the full, unpadded texture.
    pub fn tile(&self) -> AtlasTile {
        self.tile
    }

    /// Window/device identity used to reject stale frames.
    pub fn epoch(&self) -> u64 {
        self.device.epoch()
    }

    /// Fence value to wait on before overwriting a retired frame. A skipped
    /// frame still has the producer's own completion value.
    pub fn last_signal(&self) -> Result<u64> {
        let last = self.view.last.load(Ordering::Acquire);
        ensure!(
            last < u64::MAX && unsafe { self.view.fence.GetCompletedValue() } != u64::MAX,
            "D3D11 video fence lost"
        );
        Ok(last)
    }

    /// Publish the next readable contents of this texture.
    ///
    /// # Safety
    /// The producer must have submitted a signal on the imported fence
    /// after finishing all writes and retiring every previous lease.
    pub unsafe fn publish(&mut self, value: u64) -> Result<()> {
        ensure!(
            value < u64::MAX && self.last_signal()? < value,
            "invalid D3D11 fence value"
        );
        self.view.last.store(value, Ordering::Release);
        Ok(())
    }
}

impl Drop for SharedVideoTexture {
    fn drop(&mut self) {
        self.device
            .0
            .views
            .lock()
            .remove(&self.tile.texture_id.index);
    }
}

impl DirectXAtlas {
    pub(crate) fn with_polychrome_view(
        &self,
        id: AtlasTextureId,
        draw: impl FnOnce(&[Option<ID3D11ShaderResourceView>]) -> Result<()>,
    ) -> Result<()> {
        if id.index < VIDEO_BASE {
            return self.get_texture_view(id).map_or(Ok(()), |view| draw(&view));
        }
        let registry = self.video.lock();
        let (Some(device), Some(context)) = (&registry.device, &registry.context) else {
            return Ok(());
        };
        let Some(view) = device.0.views.lock().get(&id.index).cloned() else {
            return Ok(());
        };
        let last = view.last.load(Ordering::Acquire);
        if last == 0 || last == u64::MAX {
            return Ok(());
        }
        // A scene lease rules out producer reuse during this submission.
        // Poison before any fallible operation so an unconfirmed read cannot
        // be overwritten if Wait, drawing, or Signal fails.
        view.last.store(u64::MAX, Ordering::Release);
        unsafe { context.Wait(&view.fence, last)? };
        draw(&[Some(view.srv.clone())])?;
        unsafe {
            context.Signal(&view.fence, last + 1)?;
            // The consumer may stop presenting immediately after this draw.
            context.Flush();
        }
        view.last.store(last + 1, Ordering::Release);
        Ok(())
    }
}
