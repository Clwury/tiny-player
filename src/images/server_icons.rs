use crate::{
    app_metadata,
    server::icon::{self, Icon},
};
use anyhow::{Context as _, Result, ensure};
use gpui::RenderImage;
use image::{Frame, ImageEncoder, codecs::png::PngEncoder, imageops::FilterType};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use uuid::Uuid;

const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;
static CACHE_WRITE: Mutex<()> = Mutex::new(());

pub(crate) fn load_catalog(url: &str) -> Result<Arc<[Icon]>> {
    #[cfg(test)]
    if url == icon::DEFAULT_CATALOG_URL {
        return Ok(icon::TEST_ICONS.clone());
    }
    ensure!(
        icon::valid_icon_url(url),
        "请输入有效的 HTTP 或 HTTPS 图标库链接"
    );
    let bytes = download(url, MAX_CATALOG_BYTES).context("无法下载图标库，请检查链接或网络连接")?;
    ensure!(bytes.len() as u64 <= MAX_CATALOG_BYTES, "图标库文件过大");
    icon::parse_catalog(&bytes)
}

pub(super) fn load_icon(url: &str) -> Result<Arc<RenderImage>> {
    decode_icon(&download_icon(url)?)
}

fn download_icon(url: &str) -> Result<Vec<u8>> {
    let bytes = download(url, MAX_ICON_BYTES).context("下载服务器图标失败")?;
    ensure!(bytes.len() as u64 <= MAX_ICON_BYTES, "服务器图标过大");
    Ok(bytes)
}

fn download(url: &str, limit: u64) -> Result<Vec<u8>> {
    // Reuse connections for the grid, independently of all Emby sessions.
    static CLIENT: LazyLock<reqwest::Result<reqwest::blocking::Client>> = LazyLock::new(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
    });
    let response = CLIENT
        .as_ref()?
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache, no-store")
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response.take(limit + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn cache_server_icon(url: &str) -> Result<Arc<RenderImage>> {
    load_cached_icon_in(url, &app_metadata::cache_dir()?.join("server-icons"))
}

fn icon_cache_path(url: &str, directory: &Path) -> PathBuf {
    // Stable FNV-1a keys keep filenames bounded and include the entire URL.
    let key = url.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    directory.join(format!("{key:016x}.img"))
}

fn read_cached_icon(path: &Path) -> Option<Arc<RenderImage>> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_ICON_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return None;
    }
    decode_icon(&bytes).ok()
}

fn load_cached_icon_in(url: &str, directory: &Path) -> Result<Arc<RenderImage>> {
    if let Some(image) = read_cached_icon(&icon_cache_path(url, directory)) {
        return Ok(image);
    }
    let bytes = download_icon(url)?;
    let image = decode_icon(&bytes)?;
    PendingIcon::write(url, directory, &bytes)?.commit_if_missing(image)
}

/// A cancelled picker can finish writing a temporary file, but only the
/// current selection can publish it to the shared card cache.
pub(crate) struct PendingIcon {
    temporary: PathBuf,
    destination: PathBuf,
}

impl PendingIcon {
    pub(crate) fn from_preview(url: &str, image: &RenderImage) -> Result<Self> {
        let directory = app_metadata::cache_dir()?.join("server-icons");
        Self::from_preview_in(url, image, &directory)
    }

    fn from_preview_in(url: &str, image: &RenderImage, directory: &Path) -> Result<Self> {
        // GPUI stores BGRA. Encode just the chosen 96px preview, so scrolling
        // the catalog never retains or writes the full-size originals.
        let mut rgba = image.as_bytes(0).context("解析服务器图标失败")?.to_vec();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let size = image.size(0);
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(
                &rgba,
                size.width.0 as u32,
                size.height.0 as u32,
                image::ExtendedColorType::Rgba8,
            )
            .context("保存服务器图标缓存失败")?;
        Self::write(url, directory, &bytes)
    }

    fn write(url: &str, directory: &Path, bytes: &[u8]) -> Result<Self> {
        fs::create_dir_all(directory).context("创建服务器图标缓存目录失败")?;
        let destination = icon_cache_path(url, directory);
        let pending = Self {
            temporary: destination.with_extension(format!("{}.tmp", Uuid::new_v4())),
            destination,
        };
        fs::write(&pending.temporary, bytes).context("保存服务器图标缓存失败")?;
        Ok(pending)
    }

    pub(crate) fn commit(self) -> Result<()> {
        let _guard = CACHE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        self.publish()
    }

    fn commit_if_missing(self, image: Arc<RenderImage>) -> Result<Arc<RenderImage>> {
        // A card download started before the selection must not overwrite it.
        let _guard = CACHE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = read_cached_icon(&self.destination) {
            return Ok(current);
        }
        self.publish()?;
        Ok(image)
    }

    fn publish(self) -> Result<()> {
        fs::rename(&self.temporary, &self.destination).context("保存服务器图标缓存失败")
    }
}

impl Drop for PendingIcon {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

fn decode_icon(bytes: &[u8]) -> Result<Arc<RenderImage>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().context("解析服务器图标失败")?;
    // Keep enough detail for the 32px card icon on high density displays.
    let mut image = image.resize(96, 96, FilterType::Lanczos3).to_rgba8();
    for pixel in image.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new([Frame::new(image)])))
}

#[cfg(test)]
pub(crate) mod tests;
