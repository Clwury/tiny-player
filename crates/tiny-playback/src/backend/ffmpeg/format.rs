use super::avio::{CachedAvio, CachedInputSource, input_format_options, should_cache_http_url};
use std::{
    ffi::{CStr, CString},
    os::raw::{c_int, c_void},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use ffmpeg_sys_next as ffi;

use crate::backend::PlaybackFileInfo;

use super::{
    FfmpegControl, HttpRingCache, InputProbeProfile, ffmpeg_error, nsecs_to_timestamp,
    seconds_to_nsecs, stream_frame_duration_nsecs, timestamp_to_nsecs,
};

// FFmpeg copies this callback into the protocol during open. Bind the
// demux owner's generation only after probing, when the first permit arrives.
struct FormatInterrupt {
    control: Arc<FfmpegControl>,
    current: OnceLock<Arc<AtomicU64>>,
    active: AtomicU64,
}

unsafe extern "C" fn ffmpeg_interrupt_callback(opaque: *mut c_void) -> c_int {
    // SAFETY: the allocation is kept alive through avformat_close_input.
    let Some(interrupt) = (unsafe { opaque.cast::<FormatInterrupt>().as_ref() }) else {
        return 0;
    };
    (interrupt.control.should_stop()
        || interrupt.current.get().is_some_and(|current| {
            current.load(Ordering::Acquire) != interrupt.active.load(Ordering::Acquire)
        })) as c_int
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NativeReadPosition {
    offset: i64,
    bytes_read: i64,
}

pub(super) struct FormatContext {
    ptr: *mut ffi::AVFormatContext,
    _cached_io: Option<CachedAvio>,
    native_http: bool,
    pending_native_read: Option<NativeReadPosition>,
    interrupt: Option<Box<FormatInterrupt>>,
}

impl FormatContext {
    #[cfg(test)]
    pub(super) fn with_streams_for_test(streams: &[(ffi::AVMediaType, ffi::AVCodecID)]) -> Self {
        let input = Self {
            ptr: unsafe { ffi::avformat_alloc_context() },
            _cached_io: None,
            native_http: false,
            pending_native_read: None,
            interrupt: None,
        };
        assert!(!input.ptr.is_null(), "test format context allocates");
        for &(kind, codec_id) in streams {
            let stream = unsafe { ffi::avformat_new_stream(input.ptr, ptr::null()) };
            assert!(!stream.is_null(), "test stream allocates");
            unsafe {
                (*stream).time_base = ffi::AVRational { num: 1, den: 1_000 };
                let parameters = &mut *(*stream).codecpar;
                parameters.codec_type = kind;
                parameters.codec_id = codec_id;
                parameters.width = 16;
                parameters.height = 16;
            }
        }
        input
    }

    pub(super) fn open(
        url: &str,
        http_headers: &[(String, String)],
        probe_profile: InputProbeProfile,
        cached_source: &CachedInputSource,
        control: Arc<FfmpegControl>,
    ) -> std::result::Result<Self, String> {
        let cached_io = cached_source.cached_avio()?;
        Self::open_with_cached_io(url, http_headers, probe_profile, control, cached_io)
    }

    fn open_with_cached_io(
        url: &str,
        http_headers: &[(String, String)],
        probe_profile: InputProbeProfile,
        control: Arc<FfmpegControl>,
        mut cached_io: Option<CachedAvio>,
    ) -> std::result::Result<Self, String> {
        let url_cstring = CString::new(url).map_err(|_| "播放地址包含无效字符".to_string())?;
        let mut options = input_format_options(url, http_headers, probe_profile)?;
        let mut context = unsafe { ffi::avformat_alloc_context() };
        if context.is_null() {
            unsafe { ffi::av_dict_free(&mut options) };
            return Err("FFmpeg 分配输入上下文失败".to_string());
        }

        let interrupt = Box::new(FormatInterrupt {
            control,
            current: OnceLock::new(),
            active: AtomicU64::new(0),
        });
        unsafe {
            (*context).interrupt_callback.callback = Some(ffmpeg_interrupt_callback);
            (*context).interrupt_callback.opaque = ptr::from_ref(&*interrupt).cast_mut().cast();
            if let Some(cached_io) = cached_io.as_mut() {
                (*context).pb = cached_io.as_mut_ptr();
                (*context).flags |= ffi::AVFMT_FLAG_CUSTOM_IO;
            }
        }

        let result = unsafe {
            ffi::avformat_open_input(
                &mut context,
                url_cstring.as_ptr(),
                ptr::null_mut(),
                &mut options,
            )
        };
        unsafe { ffi::av_dict_free(&mut options) };
        if result < 0 {
            if !context.is_null() {
                unsafe { ffi::avformat_close_input(&mut context) };
            }
            return Err(format!("FFmpeg 打开媒体失败：{}", ffmpeg_error(result)));
        }

        Ok(Self {
            ptr: context,
            native_http: cached_io.is_none() && should_cache_http_url(url),
            _cached_io: cached_io,
            pending_native_read: None,
            interrupt: Some(interrupt),
        })
    }

    pub(super) fn find_stream_info(&mut self) -> std::result::Result<(), String> {
        let result = unsafe { ffi::avformat_find_stream_info(self.ptr, ptr::null_mut()) };
        if let Some(cache) = self.cached_io_cache() {
            cache.finish_metadata_probe();
        }
        if result < 0 {
            return Err(format!("FFmpeg 探测媒体流失败：{}", ffmpeg_error(result)));
        }
        Ok(())
    }

    pub(super) fn best_stream(
        &self,
        media_type: ffi::AVMediaType,
    ) -> std::result::Result<Option<StreamInfo>, String> {
        let mut decoder: *const ffi::AVCodec = ptr::null();
        let index =
            unsafe { ffi::av_find_best_stream(self.ptr, media_type, -1, -1, &mut decoder, 0) };
        if index == ffi::AVERROR_STREAM_NOT_FOUND || index == ffi::AVERROR_DECODER_NOT_FOUND {
            return Ok(None);
        }
        if index < 0 {
            return Err(format!("FFmpeg 选择媒体流失败：{}", ffmpeg_error(index)));
        }

        let stream = self.stream(index)?;
        let codecpar = unsafe { (*stream).codecpar };
        if codecpar.is_null() {
            return Err("FFmpeg 媒体流缺少 codec 参数".to_string());
        }
        let time_base = unsafe { (*stream).time_base };
        let start_nsecs = unsafe { timestamp_to_nsecs((*stream).start_time, time_base) };
        let frame_duration_nsecs = unsafe { stream_frame_duration_nsecs(stream) };
        Ok(Some(StreamInfo {
            index,
            stream,
            decoder,
            codec_id: unsafe { (*codecpar).codec_id },
            time_base,
            start_nsecs,
            frame_duration_nsecs,
        }))
    }

    pub(super) fn stream_by_index(
        &self,
        index: usize,
        media_type: ffi::AVMediaType,
    ) -> std::result::Result<StreamInfo, String> {
        let stream =
            self.stream(c_int::try_from(index).map_err(|_| "FFmpeg 媒体流索引无效".to_string())?)?;
        let codecpar = unsafe { (*stream).codecpar };
        if codecpar.is_null() {
            return Err("FFmpeg 媒体流缺少 codec 参数".to_string());
        }
        if unsafe { (*codecpar).codec_type } != media_type {
            return Err("FFmpeg 媒体流类型与所选轨道不匹配".to_string());
        }

        let decoder = unsafe { ffi::avcodec_find_decoder((*codecpar).codec_id) };
        if decoder.is_null() {
            return Err("FFmpeg 未找到所选媒体流的解码器".to_string());
        }
        let time_base = unsafe { (*stream).time_base };
        let start_nsecs = unsafe { timestamp_to_nsecs((*stream).start_time, time_base) };
        let frame_duration_nsecs = unsafe { stream_frame_duration_nsecs(stream) };
        Ok(StreamInfo {
            index: c_int::try_from(index).map_err(|_| "FFmpeg 媒体流索引无效".to_string())?,
            stream,
            decoder,
            codec_id: unsafe { (*codecpar).codec_id },
            time_base,
            start_nsecs,
            frame_duration_nsecs,
        })
    }

    pub(super) fn streams(&self) -> std::result::Result<Vec<StreamInfo>, String> {
        let stream_count = unsafe { (*self.ptr).nb_streams as usize };
        let mut streams = Vec::with_capacity(stream_count);
        for index in 0..stream_count {
            let stream = self
                .stream(c_int::try_from(index).map_err(|_| "FFmpeg 媒体流索引无效".to_string())?)?;
            let codecpar = unsafe { (*stream).codecpar };
            if codecpar.is_null() {
                continue;
            }
            let decoder = unsafe { ffi::avcodec_find_decoder((*codecpar).codec_id) };
            let time_base = unsafe { (*stream).time_base };
            let start_nsecs = unsafe { timestamp_to_nsecs((*stream).start_time, time_base) };
            let frame_duration_nsecs = unsafe { stream_frame_duration_nsecs(stream) };
            streams.push(StreamInfo {
                index: c_int::try_from(index).map_err(|_| "FFmpeg 媒体流索引无效".to_string())?,
                stream,
                decoder,
                codec_id: unsafe { (*codecpar).codec_id },
                time_base,
                start_nsecs,
                frame_duration_nsecs,
            });
        }
        Ok(streams)
    }

    fn stream(&self, index: c_int) -> std::result::Result<*mut ffi::AVStream, String> {
        let index = usize::try_from(index).map_err(|_| "FFmpeg 媒体流索引无效".to_string())?;
        let stream_count = unsafe { (*self.ptr).nb_streams as usize };
        if index >= stream_count {
            return Err("FFmpeg 媒体流索引越界".to_string());
        }
        let stream = unsafe { *(*self.ptr).streams.add(index) };
        if stream.is_null() {
            return Err("FFmpeg 媒体流为空".to_string());
        }
        Ok(stream)
    }

    pub(super) fn duration_seconds(&self) -> Option<f64> {
        let duration = unsafe { (*self.ptr).duration };
        if duration <= 0 || duration == ffi::AV_NOPTS_VALUE {
            return None;
        }
        Some(duration as f64 / ffi::AV_TIME_BASE as f64)
    }

    pub(super) fn playback_file_info(&self) -> PlaybackFileInfo {
        let format = unsafe { self.ptr.as_ref().map(|context| context.iformat) }
            .filter(|format| !format.is_null());
        let format_name = format.and_then(|format| unsafe { non_empty_c_string((*format).name) });
        let format_description =
            format.and_then(|format| unsafe { non_empty_c_string((*format).long_name) });
        let bitrate = unsafe { self.ptr.as_ref().map(|context| context.bit_rate) }
            .filter(|bitrate| *bitrate > 0)
            .and_then(|bitrate| u64::try_from(bitrate).ok());

        PlaybackFileInfo {
            format_name,
            format_description,
            bitrate,
        }
    }

    pub(super) fn cached_io_cache(&self) -> Option<HttpRingCache> {
        self._cached_io.as_ref().map(CachedAvio::cache)
    }

    pub(super) fn begin_demux_input(&mut self, generation: u64, current: &Arc<AtomicU64>) {
        if let Some(io) = self._cached_io.as_mut() {
            io.begin_demux_input(generation, current);
        } else if self.native_http
            && let Some(interrupt) = &self.interrupt
        {
            interrupt.active.store(generation, Ordering::Release);
            interrupt.current.get_or_init(|| Arc::clone(current));
            // Only the demux owner touches the AVIO context between calls.
            if let Some(io) = unsafe { (*self.ptr).pb.as_mut() }
                && io.error == ffi::AVERROR_EXIT
            {
                io.error = 0;
                io.eof_reached = 0;
                self.pending_native_read = NativeReadPosition::unbuffered(io);
            }
        }
    }

    pub(super) fn native_http_bytes_read(&self) -> Option<u64> {
        if !self.native_http {
            return None;
        }
        // SAFETY: The demux/input owner calls this on the same thread that
        // reads this live format context. AVIO owns its monotonic bytes_read
        // counter; using packet sizes or the seek position would count cached
        // reads and seeks as network downloads.
        let io = unsafe { (*self.ptr).pb };
        if io.is_null() {
            return None;
        }
        u64::try_from(unsafe { (*io).bytes_read }).ok()
    }

    pub(super) fn shutdown_cached_io_on_drop(&mut self) {
        if let Some(cached_io) = self._cached_io.as_mut() {
            cached_io.shutdown_cache_on_drop();
        }
    }

    pub(super) fn seek_stream(
        &mut self,
        stream: StreamInfo,
        position_seconds: f64,
    ) -> std::result::Result<(), String> {
        if let Some(cache) = self.cached_io_cache() {
            cache.finish_metadata_probe();
        }
        let target_nsecs =
            seconds_to_nsecs(position_seconds).saturating_add(stream.start_nsecs.unwrap_or(0));
        let timestamp = nsecs_to_timestamp(target_nsecs, stream.time_base);
        tracing::debug!(
            stream_index = stream.index,
            position_seconds,
            target_nsecs,
            timestamp,
            "seeking FFmpeg input stream"
        );
        // For a short forward move AVIO can read through the gap during
        // av_seek_frame itself. Bypass that path only if the previous native
        // seek (or interrupted read) has not delivered any bytes.
        let io = unsafe { (*self.ptr).pb };
        let restore_direct = if let Some(pending) = self.pending_native_read
            && let Some(io) = unsafe { io.as_mut() }
            && NativeReadPosition::unbuffered(io) == Some(pending)
        {
            Some(std::mem::replace(&mut io.direct, 1))
        } else {
            None
        };
        let result = unsafe {
            ffi::av_seek_frame(self.ptr, stream.index, timestamp, ffi::AVSEEK_FLAG_BACKWARD)
        };
        if let Some(direct) = restore_direct
            && unsafe { (*self.ptr).pb } == io
        {
            unsafe { (*io).direct = direct };
        }
        if result < 0 {
            return Err(format!("FFmpeg 跳转媒体位置失败：{}", ffmpeg_error(result)));
        }
        if self.native_http {
            self.refresh_stalled_native_seek()?;
        }
        Ok(())
    }

    fn refresh_stalled_native_seek(&mut self) -> std::result::Result<(), String> {
        // SAFETY: the demux owner exclusively owns this live input.
        let io = unsafe { (*self.ptr).pb };
        let pending = unsafe { io.as_ref() }.and_then(NativeReadPosition::unbuffered);
        let previous = std::mem::replace(&mut self.pending_native_read, pending);
        let Some(position) = pending.filter(|pos| Some(*pos) == previous) else {
            return Ok(());
        };
        // FFmpeg can optimize a same-offset seek away, retaining the stalled
        // HTTP response even after AVERROR_EXIT. Seek one byte back and then
        // forward through AVIO so the protocol reopens with its own headers,
        // interrupt callback and accounting intact.
        let target = position.offset;
        tracing::debug!(target, "renewing stalled native HTTP seek");
        // With no unread data this just drops rewind history. Otherwise
        // even target - 1 may be served from the previous AVIO buffer.
        unsafe { ffi::avio_flush(io) };
        let adjacent = if target > 0 { target - 1 } else { 1 };
        for offset in [adjacent, target] {
            // At the start of the file bypass AVIO's short forward read,
            // which would wait for the original blocked response.
            let direct = unsafe { (*io).direct };
            if target == 0 {
                unsafe { (*io).direct = 1 };
            }
            let result = unsafe { ffi::avio_seek(io, offset, ffi::SEEK_SET) };
            unsafe { (*io).direct = direct };
            if result != offset {
                return Err(format!(
                    "FFmpeg 恢复 HTTP 读取失败，目标偏移 {offset}，返回值 {result}"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn as_mut_ptr(&mut self) -> *mut ffi::AVFormatContext {
        self.ptr
    }
}

impl NativeReadPosition {
    fn unbuffered(io: &ffi::AVIOContext) -> Option<Self> {
        (io.seekable & ffi::AVIO_SEEKABLE_NORMAL != 0 && io.pos >= 0 && io.buf_ptr == io.buf_end)
            .then_some(Self {
                offset: io.pos,
                bytes_read: io.bytes_read,
            })
    }
}

unsafe fn non_empty_c_string(value: *const std::os::raw::c_char) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let value = unsafe { CStr::from_ptr(value) }.to_string_lossy();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

unsafe impl Send for FormatContext {}

impl Drop for FormatContext {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ffi::avformat_close_input(&mut self.ptr) };
        }
    }
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(super) struct StreamInfo {
    pub(super) index: c_int,
    pub(super) stream: *mut ffi::AVStream,
    pub(super) decoder: *const ffi::AVCodec,
    pub(super) codec_id: ffi::AVCodecID,
    pub(super) time_base: ffi::AVRational,
    pub(super) start_nsecs: Option<u64>,
    pub(super) frame_duration_nsecs: Option<u64>,
}

unsafe impl Send for StreamInfo {}
