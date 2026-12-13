use std::{
    os::raw::{c_int, c_void},
    slice,
};

use ffmpeg_sys_next as ffi;

use super::super::HTTP_CACHE_MAX_READ_CHUNK_BYTES;
use super::DemuxInput;
use super::cache::{CacheReadResult, HttpCacheRangeKind, HttpRingCache};

pub(super) struct CachedAvioReader {
    cache: HttpRingCache,
    read_pos: u64,
    pub(super) demux_input: Option<DemuxInput>,
    // The seek callback can start a Range before the first read even runs.
    // Keep its owner until a byte is delivered or another seek moves the cursor.
    pending_byte_generation: Option<u64>,
}

impl CachedAvioReader {
    pub(super) fn new(cache: HttpRingCache) -> Self {
        Self {
            cache,
            read_pos: 0,
            demux_input: None,
            pending_byte_generation: None,
        }
    }

    fn superseded(&self) -> bool {
        self.demux_input
            .as_ref()
            .is_some_and(DemuxInput::superseded)
    }

    fn generation(&self) -> u64 {
        self.demux_input
            .as_ref()
            .map_or(0, |input| input.generation)
    }
}

pub(super) unsafe extern "C" fn cached_avio_read_packet(
    opaque: *mut c_void,
    buf: *mut u8,
    buf_size: c_int,
) -> c_int {
    if opaque.is_null() || buf.is_null() || buf_size <= 0 {
        return ffi::AVERROR(ffi::EINVAL);
    }
    let reader = unsafe { &mut *(opaque as *mut CachedAvioReader) };
    // FFmpeg can satisfy a same-keyframe seek without a second seek callback.
    let renew_missing_byte = reader
        .pending_byte_generation
        .take()
        .is_some_and(|generation| generation != reader.generation());
    let output_len = (buf_size as usize).min(HTTP_CACHE_MAX_READ_CHUNK_BYTES);
    let output = unsafe { slice::from_raw_parts_mut(buf, output_len) };
    match reader.cache.read_at(
        reader.read_pos,
        output,
        reader.demux_input.as_ref(),
        renew_missing_byte,
    ) {
        CacheReadResult::Data(read) => {
            if read < output.len() {
                tracing::trace!(
                    read_pos = reader.read_pos,
                    read,
                    requested = output.len(),
                    next_read_pos = reader.read_pos.saturating_add(read as u64),
                    "cached FFmpeg AVIO read returned short data"
                );
            }
            reader.read_pos = reader.read_pos.saturating_add(read as u64);
            c_int::try_from(read).unwrap_or(c_int::MAX)
        }
        CacheReadResult::Eof => {
            tracing::debug!(
                read_pos = reader.read_pos,
                requested = output.len(),
                "cached FFmpeg AVIO read reached EOF"
            );
            ffi::AVERROR_EOF
        }
        #[cfg(test)]
        CacheReadResult::WouldBlock => ffi::AVERROR(ffi::EAGAIN),
        CacheReadResult::Interrupted => {
            if reader.superseded() {
                reader.pending_byte_generation = Some(reader.generation());
            }
            tracing::debug!(
                read_pos = reader.read_pos,
                requested = output.len(),
                "cached FFmpeg AVIO read interrupted"
            );
            ffi::AVERROR_EXIT
        }
        CacheReadResult::Error(error) => {
            tracing::warn!(%error, "cached FFmpeg AVIO read failed");
            ffi::AVERROR(ffi::EIO)
        }
    }
}

pub(super) unsafe extern "C" fn cached_avio_seek(
    opaque: *mut c_void,
    offset: i64,
    whence: c_int,
) -> i64 {
    if opaque.is_null() {
        return i64::from(ffi::AVERROR(ffi::EINVAL));
    }
    let reader = unsafe { &mut *(opaque as *mut CachedAvioReader) };
    if reader.superseded() {
        return i64::from(ffi::AVERROR_EXIT);
    }
    let seek_mode = whence & !ffi::AVSEEK_FORCE;
    let next = match seek_mode {
        ffi::SEEK_SET => Some(offset),
        ffi::SEEK_CUR => i64::try_from(reader.read_pos)
            .ok()
            .and_then(|position| position.checked_add(offset)),
        ffi::AVSEEK_SIZE | ffi::SEEK_END => {
            let len = reader
                .cache
                .content_len(reader.demux_input.as_ref())
                .and_then(|len| i64::try_from(len).ok());
            if reader.superseded() {
                return i64::from(ffi::AVERROR_EXIT);
            }
            if seek_mode == ffi::AVSEEK_SIZE {
                return len.unwrap_or_else(|| i64::from(ffi::AVERROR(ffi::EIO)));
            }
            len.and_then(|len| len.checked_add(offset))
        }
        _ => None,
    };
    let Some(next) = next else {
        return i64::from(ffi::AVERROR(ffi::EINVAL));
    };
    if next < 0 {
        return i64::from(ffi::AVERROR(ffi::EINVAL));
    }
    let next = next as u64;
    let previous_read_pos = reader.read_pos;
    reader.read_pos = next;
    let range_kind = reader
        .cache
        .range_kind_for_seek(next, seek_mode == ffi::SEEK_END);
    tracing::debug!(
        previous_read_pos,
        next_read_pos = next,
        offset,
        whence,
        seek_mode,
        ?range_kind,
        "cached FFmpeg AVIO seek"
    );
    reader.cache.note_reader_offset(next, range_kind);
    reader.pending_byte_generation =
        (range_kind == HttpCacheRangeKind::Playback).then(|| reader.generation());
    i64::try_from(next).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::{c_int, c_void},
        sync::{Arc, atomic::AtomicU64, mpsc},
        thread,
        time::Duration,
    };

    use ffmpeg_sys_next as ffi;

    use super::super::{CachedAvio, DemuxInput, HttpRingCache, HttpRingCacheState};
    use super::{CachedAvioReader, cached_avio_read_packet, cached_avio_seek};

    #[test]
    fn file_tail_seeks_after_probe_follow_the_main_playback_response() {
        for whence in [ffi::SEEK_SET | ffi::AVSEEK_FORCE, ffi::SEEK_END] {
            let len = 128 * 1024 * 1024;
            let target = len - 4096;
            let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(len));
            assert!(state.append_at(0, &[1; 1024]));
            let cache = HttpRingCache::from_state_for_test(state);
            cache.finish_metadata_probe();
            let mut reader = Box::new(CachedAvioReader::new(cache.clone()));
            let offset = if whence == ffi::SEEK_END {
                -4096
            } else {
                target as i64
            };
            let result = unsafe {
                cached_avio_seek(
                    (&mut *reader as *mut CachedAvioReader).cast::<c_void>(),
                    offset,
                    whence,
                )
            };
            assert_eq!(result, target as i64);
            assert_eq!(
                cache.shared_for_download_test().take_restart_offset(),
                Some(target)
            );
            assert!(cache.side_download_requests_for_test().is_empty());
        }
    }

    #[test]
    fn opening_tail_probe_preserves_main_response_and_is_cancelled_when_probe_finishes() {
        let len = 128 * 1024 * 1024;
        let target = len - 4096;
        let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(len));
        assert!(state.append_at(0, &[1; 1024]));
        let cache = HttpRingCache::from_state_for_test(state);
        let mut reader = Box::new(CachedAvioReader::new(cache.clone()));
        assert_eq!(
            unsafe {
                cached_avio_seek(
                    (&mut *reader as *mut CachedAvioReader).cast::<c_void>(),
                    target as i64,
                    ffi::SEEK_SET,
                )
            },
            target as i64
        );
        let _ = cache.read_cached_at(target, &mut [0; 1]);
        assert_eq!(cache.shared_for_download_test().download_offset(), 1024);
        assert!(
            cache
                .shared_for_download_test()
                .take_restart_offset()
                .is_none()
        );
        assert_eq!(cache.side_download_requests_for_test().len(), 1);
        cache.finish_metadata_probe();
        assert!(cache.side_download_requests_for_test().is_empty());
    }

    #[test]
    fn pending_cached_seek_does_not_inject_eio_from_avio_callback() {
        let cache = HttpRingCache::from_state_for_test(
            HttpRingCacheState::new(0).with_content_len_hint(Some(1_000)),
        );
        let control = cache.control_for_test();
        let mut reader = CachedAvioReader::new(cache.clone());
        reader.demux_input = Some(DemuxInput {
            generation: 5,
            current: Arc::new(AtomicU64::new(5)),
        });
        let reader = Box::into_raw(Box::new(reader));
        let reader_address = reader as usize;
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let callback = thread::spawn(move || {
            let mut output = [0_u8; 1];
            started_tx
                .send(())
                .expect("AVIO callback start signal sends");
            let result = unsafe {
                cached_avio_read_packet(
                    reader_address as *mut c_void,
                    output.as_mut_ptr(),
                    output.len() as i32,
                )
            };
            result_tx
                .send((result, output))
                .expect("AVIO callback result signal sends");
        });
        started_rx.recv().expect("AVIO callback starts");

        let seek_generation = control.request_seek();
        assert!(
            result_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "pending cached seek must leave the FFmpeg AVIO callback blocked"
        );

        control.finish_seek(seek_generation);
        let _ = cache.shared_for_download_test().append_or_restart(0, b"x");
        let (result, output) = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("cached byte wakes the FFmpeg AVIO callback");
        assert_eq!(result, 1);
        assert_ne!(result, ffi::AVERROR(ffi::EIO));
        assert_eq!(output, *b"x");

        callback.join().expect("AVIO callback thread joins");
        unsafe { drop(Box::from_raw(reader)) };
    }

    #[test]
    fn a_late_first_byte_satisfies_the_replacement_seek_without_another_restart() {
        let cache = HttpRingCache::from_state_for_test(
            HttpRingCacheState::new(0).with_content_len_hint(Some(1024)),
        );
        let mut io = CachedAvio::from_cache(cache.clone(), false).unwrap();
        cache.finish_metadata_probe();
        let current = Arc::new(AtomicU64::new(1));
        io.begin_demux_input(1, &current);
        let ptr = io.as_mut_ptr();
        assert_eq!(
            unsafe { cached_avio_seek((*ptr).opaque, 200, ffi::SEEK_SET) },
            200
        );
        let download = cache.shared_for_download_test();
        assert_eq!(download.take_restart_offset(), Some(200));
        current.store(2, std::sync::atomic::Ordering::Release);
        io.begin_demux_input(2, &current);
        let _ = download.append_or_restart(200, b"x");
        let mut byte = 0;
        assert_eq!(unsafe { ffi::avio_read(ptr, &mut byte, 1) }, 1);
        assert_eq!(byte, b'x');
        assert!(download.take_restart_offset().is_none());
    }

    #[test]
    fn superseded_permit_exits_before_read_and_the_next_permit_clears_avio_error() {
        let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(1));
        assert!(state.append_at(0, b"x"));
        let cache = HttpRingCache::from_state_for_test(state);
        let mut io = CachedAvio::from_cache(cache.clone(), false).unwrap();
        cache.finish_metadata_probe();
        // A newer seek committed after the old permit was acquired but before
        // its first callback. The old permit must leave cached bytes unread.
        let current = Arc::new(AtomicU64::new(6));
        io.begin_demux_input(5, &current);
        let mut output = [0_u8; 1];
        let ptr = io.as_mut_ptr();
        assert_eq!(
            unsafe { ffi::avio_read(ptr, output.as_mut_ptr(), 1) },
            ffi::AVERROR_EXIT
        );
        assert_eq!(unsafe { (*ptr).error }, ffi::AVERROR_EXIT);
        assert_eq!(cache.reader_offset_for_test(), 0);

        io.begin_demux_input(6, &current);
        assert_eq!(unsafe { (*ptr).error }, 0);
        assert_eq!(unsafe { (*ptr).eof_reached }, 0);
        assert_eq!(unsafe { ffi::avio_read(ptr, output.as_mut_ptr(), 1) }, 1);
        assert_eq!(output, *b"x");
    }

    #[test]
    fn shutdown_interrupt_returns_ffmpeg_exit_instead_of_io_error() {
        let cache = HttpRingCache::from_state_for_test(HttpRingCacheState::new(0));
        cache.control_for_test().shutdown();
        let mut reader = Box::new(CachedAvioReader::new(cache));
        let mut output = [0_u8; 1];

        let result = unsafe {
            cached_avio_read_packet(
                (&mut *reader as *mut CachedAvioReader).cast::<c_void>(),
                output.as_mut_ptr(),
                output.len() as c_int,
            )
        };

        assert_eq!(result, ffi::AVERROR_EXIT);
        assert_ne!(result, ffi::AVERROR(ffi::EIO));
    }
}
