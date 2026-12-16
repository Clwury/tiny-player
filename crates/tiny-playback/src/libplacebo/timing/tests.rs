use super::*;
use crate::test_logging::capture_events;

#[test]
fn delayed_peak_only_overrides_the_local_pq_detector() {
    let pq = ffi::pl_color_transfer_PL_COLOR_TRC_PQ;
    let preset = unsafe { &*ffi::pl_render_default_params.peak_detect_params };
    assert!(!preset.allow_delayed);
    let delayed = delayed_peak(pq, true).unwrap();
    assert!(delayed.allow_delayed);
    assert_eq!(delayed.smoothing_period, preset.smoothing_period);
    assert!(!preset.allow_delayed);
    assert!(delayed_peak(pq, false).is_none());
    assert!(delayed_peak(ffi::pl_color_transfer_PL_COLOR_TRC_BT_1886, true).is_none());
}

const PATH: Path = Path {
    source: RenderSize {
        width: 3840,
        height: 2160,
    },
    size: RenderSize {
        width: 1280,
        height: 720,
    },
    input: "DRM PRIME",
    color: Some(FrameColor::DolbyVisionProfile5),
    output: "DMA-BUF",
};

fn frame(stats: &mut RenderStats, path: Path, pts: u64, stages: &[(Stage, u64)]) {
    let mut now = Instant::now();
    let mut timing = RenderTiming::new(now, 2);
    for &(stage, ms) in stages {
        timing.switch(stage, now);
        now += Duration::from_millis(ms);
    }
    stats.record(timing, now, path, Some(pts));
}

#[test]
fn stage_means_include_both_plane_waits_without_counting_them_twice() {
    let events = capture_events(|| {
        let mut stats = RenderStats::default();
        frame(
            &mut stats,
            PATH,
            1,
            &[
                (Stage::Input, 2),
                (Stage::DoviPrepare, 1),
                (Stage::Input, 3),
                (Stage::RenderImage, 20),
                (Stage::TexPoll, 6),
                (Stage::InputRelease, 1),
                (Stage::TexPoll, 4),
                (Stage::InputRelease, 1),
            ],
        );
        frame(&mut stats, PATH, 2, &[(Stage::RenderImage, 22)]);
        stats.flush();
        stats.flush();
    });
    assert_eq!(events.len(), 1);
    let fields = &events[0].fields;
    assert_eq!(fields["frames"], "2");
    assert_eq!(fields["last_pts_ns"], "Some(2)");
    assert_eq!(fields["input_prepare_ms"], "2.5");
    assert_eq!(fields["dovi_prepare_ms"], "0.5");
    assert_eq!(fields["pl_render_image_ms"], "21.0");
    assert_eq!(fields["pl_tex_poll_wait_ms"], "5.0");
    assert_eq!(fields["input_release_ms"], "1.0");
    assert_eq!(fields["render_total_ms"], "30.0");
    assert_eq!(fields["render_max_ms"], "38.0");
}

#[test]
fn resize_new_slot_fallback_and_disabled_logging_split_windows() {
    let events = capture_events(|| {
        let mut stats = RenderStats::default();
        let full = Path {
            size: RenderSize {
                width: 2560,
                height: 1440,
            },
            ..PATH
        };
        let cpu = Path {
            output: "CPU BGRA",
            ..full
        };
        frame(&mut stats, PATH, 1, &[(Stage::RenderImage, 25)]);
        frame(&mut stats, full, 2, &[(Stage::RenderImage, 60)]);
        frame(&mut stats, full, 3, &[(Stage::SlotNew, 105)]);
        frame(&mut stats, full, 4, &[(Stage::RenderImage, 70)]);
        frame(&mut stats, cpu, 5, &[(Stage::Readback, 24)]);
        stats.record(RenderTiming::default(), Instant::now(), cpu, None);
        for pts in 0..WINDOW {
            frame(&mut stats, cpu, u64::from(pts), &[(Stage::Readback, 2)]);
        }
        assert!(stats.path.is_none());
    });
    assert_eq!(events.len(), 5);
    assert_eq!(events[0].fields["render_total_ms"], "25.0");
    assert_eq!(events[1].fields["render_total_ms"], "60.0");
    assert_eq!(events[2].fields["slot_new_ms"], "105.0");
    assert_eq!(events[3].fields["render_total_ms"], "70.0");
    assert_eq!(events[4].fields["frames"], WINDOW.to_string());
    assert_eq!(events[4].fields["pl_tex_download_ms"], "2.0");
}

#[test]
fn disabled_timing_skips_measurement_and_gpu_queries() {
    let mut timing = RenderTiming::default();
    timing.enter(Stage::RenderImage);
    assert!(timing.since.is_none());
    assert!(!timing.sample_gpu);
    assert!(
        capture_events(|| {
            let mut stats = RenderStats::default();
            stats.record(timing, Instant::now(), PATH, None);
            stats.flush();
        })
        .is_empty()
    );
}

#[test]
fn gpu_callback_copies_shader_info_and_distinguishes_missing_samples() {
    let events = capture_events(|| {
        let mut passes = Vec::<gpu::Pass>::new();
        let mut capture = gpu::Capture {
            since: Instant::now(),
            passes: &mut passes,
        };
        // Match the callback's borrowed data lifetime and invalidate it
        // before any events are formatted.
        unsafe {
            let description = std::ffi::CString::new("color decoding").unwrap();
            let mut shader: ffi::pl_shader_info_t = std::mem::zeroed();
            shader.description = description.as_ptr();
            let mut pass: ffi::pl_dispatch_info = std::mem::zeroed();
            pass.shader = &shader;
            let mut info: ffi::pl_render_info = std::mem::zeroed();
            for (samples, last, average) in [(0, 0, 0), (2, 2_500_000, 1_750_000)] {
                pass.num_samples = samples;
                pass.last = last;
                pass.average = average;
                info.pass = &pass;
                gpu::collect(std::ptr::from_mut(&mut capture).cast(), &info);
            }
        }
        for pass in passes {
            pass.log(PATH, Some(123));
        }
    });
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].fields["samples"], "0");
    assert!(!events[0].fields.contains_key("gpu_last_ms"));
    assert_eq!(events[1].fields["shader"], "color decoding");
    assert!(events[1].fields.contains_key("callback_interval_ms"));
    assert_eq!(events[1].fields["gpu_last_ms"], "2.5");
    assert_eq!(events[1].fields["gpu_average_ms"], "1.75");
}

#[cfg(target_os = "linux")]
#[test]
fn asynchronous_import_excludes_time_spent_working_on_other_frames() {
    let events = capture_events(|| {
        let mut stats = RenderStats::default();
        let now = Instant::now();
        let mut timing = RenderTiming::new(now, 2);
        timing.switch(Stage::RenderImage, now);
        timing.switch(Stage::OutputImport, now + Duration::from_millis(4));
        timing.exclude_idle(Duration::from_millis(52));
        timing.exclude_idle(Duration::from_millis(8));
        stats.record(timing, now + Duration::from_millis(65), PATH, Some(1));
        stats.flush();
    });
    let fields = &events[0].fields;
    assert_eq!(fields["output_import_ms"], "1.0");
    assert_eq!(fields["output_import_pending_ms"], "60.0");
    assert_eq!(fields["render_total_ms"], "5.0");
}
