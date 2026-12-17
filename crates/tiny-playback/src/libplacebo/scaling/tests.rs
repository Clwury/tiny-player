use super::*;

const SOURCE: RenderSize = RenderSize {
    width: 3840,
    height: 2160,
};
const TARGET: RenderSize = RenderSize {
    width: 2560,
    height: 1440,
};

fn fullscreen() -> Playback {
    Playback {
        fullscreen: true,
        budget: Some(Duration::from_millis(40)),
        ..Default::default()
    }
}

fn sample(controller: &mut Controller, frames: usize, gpu_ms: Option<u64>) -> Scaling {
    for _ in 0..frames {
        controller.select_mode(Mode::Auto, fullscreen(), SOURCE, TARGET, 0);
        controller.observe(
            Duration::from_millis(1),
            gpu_ms.map(Duration::from_millis),
            false,
        );
    }
    controller.select_mode(Mode::Auto, fullscreen(), SOURCE, TARGET, 0)
}

#[test]
fn asynchronous_submission_alone_does_not_prove_gpu_headroom() {
    let mut controller = Controller::default();
    assert_eq!(sample(&mut controller, 100, None), Scaling::Performance);
    assert_eq!(sample(&mut controller, 100, Some(30)), Scaling::Performance);
    assert_eq!(sample(&mut controller, 19, Some(12)), Scaling::Performance);
    assert_eq!(sample(&mut controller, 3, Some(12)), Scaling::Balanced);
    assert_eq!(sample(&mut controller, 100, Some(25)), Scaling::Balanced);
    assert_eq!(sample(&mut controller, 60, Some(12)), Scaling::Quality);
}

#[test]
fn untimed_previews_do_not_assume_a_frame_rate() {
    let mut controller = Controller::default();
    let playback = Playback {
        budget: None,
        ..fullscreen()
    };
    for _ in 0..100 {
        assert_eq!(
            controller.select_mode(Mode::Auto, playback, SOURCE, TARGET, 0),
            Scaling::Performance
        );
        controller.observe(
            Duration::from_millis(1),
            Some(Duration::from_millis(4)),
            false,
        );
    }
    assert_eq!(sample(&mut controller, 20, Some(10)), Scaling::Balanced);
}

#[test]
fn isolated_spikes_do_not_reduce_quality_and_recovery_after_overload_is_slow() {
    let mut controller = Controller::default();
    assert_eq!(sample(&mut controller, 70, Some(10)), Scaling::Quality);
    let slow = Duration::from_millis(42);
    controller.observe(slow, Some(slow), false);
    assert_eq!(sample(&mut controller, 1, Some(12)), Scaling::Quality);
    controller.observe(slow, Some(slow), false);
    controller.observe(slow, Some(slow), false);
    assert_eq!(sample(&mut controller, 124, Some(10)), Scaling::Balanced);
    assert_eq!(sample(&mut controller, 1, Some(10)), Scaling::Quality);
    assert_eq!(sample(&mut controller, 20, Some(42)), Scaling::Performance);
}

#[test]
fn a_new_drop_reduces_quality_once_and_generation_or_size_changes_reset_history() {
    let mut controller = Controller::default();
    assert_eq!(sample(&mut controller, 70, Some(10)), Scaling::Quality);
    let mut playback = fullscreen();
    playback.drops = 2;
    for _ in 0..2 {
        assert_eq!(
            controller.select_mode(Mode::Auto, playback, SOURCE, TARGET, 0),
            Scaling::Balanced
        );
    }
    assert_eq!(
        controller.select_mode(Mode::Auto, playback, SOURCE, TARGET, 1),
        Scaling::Performance
    );
    assert_eq!(sample(&mut controller, 70, Some(10)), Scaling::Quality);
    assert_eq!(
        controller.select_mode(Mode::Auto, fullscreen(), TARGET, TARGET, 0),
        Scaling::Performance
    );
}

#[test]
fn resizing_and_pinned_filters_do_not_affect_windowed_or_paused_frames() {
    let mut controller = Controller::default();
    let resize = Playback {
        resizing: true,
        ..Default::default()
    };
    for (mode, transition, steady) in [
        (Mode::Auto, Scaling::Performance, Scaling::Performance),
        (Mode::Native, Scaling::Performance, Scaling::Performance),
        (Mode::Legacy, Scaling::Balanced, Scaling::Quality),
        (
            Mode::Fixed(Scaling::Balanced),
            Scaling::Balanced,
            Scaling::Balanced,
        ),
        (
            Mode::Fixed(Scaling::Quality),
            Scaling::Quality,
            Scaling::Quality,
        ),
        (
            Mode::Fixed(Scaling::Performance),
            Scaling::Performance,
            Scaling::Performance,
        ),
    ] {
        assert_eq!(
            controller.select_mode(mode, resize, SOURCE, TARGET, 0),
            transition
        );
        assert!(!controller.measuring());
        assert_eq!(
            controller.select_mode(mode, fullscreen(), SOURCE, TARGET, 0),
            steady
        );
        assert_eq!(
            controller.measuring(),
            matches!(mode, Mode::Auto | Mode::Native)
        );
        assert_eq!(
            controller.select_mode(mode, Playback::default(), SOURCE, TARGET, 0),
            Scaling::Quality
        );
        assert!(!controller.measuring());
    }
}

fn simulate(
    controller: &mut Controller,
    mode: Mode,
    playback: Playback,
    target: RenderSize,
    frames: usize,
    gpu_ms: u64,
) -> RenderSize {
    for _ in 0..frames {
        controller.select_mode(mode, playback, SOURCE, target, 0);
        controller.observe(
            Duration::from_millis(1),
            Some(Duration::from_millis(gpu_ms)),
            false,
        );
    }
    controller.output_size(playback, SOURCE, target, 0)
}

#[test]
fn sustained_busy_inputs_and_high_gpu_load_detect_overload_without_worker_stalls() {
    let mut controller = Controller::default();
    let mut sample = |frames, busy, gpu_ms: Option<u64>| {
        for _ in 0..frames {
            controller.select_mode(Mode::Auto, fullscreen(), SOURCE, SOURCE, 0);
            controller.observe(
                Duration::from_micros(400),
                gpu_ms.map(Duration::from_millis),
                busy,
            );
        }
        controller.output_size(fullscreen(), SOURCE, SOURCE, 0)
    };
    // Budget is 40 ms. Neither signal alone should reduce the native size.
    assert_eq!(sample(20, true, Some(30)), SOURCE);
    assert_eq!(sample(20, false, Some(36)), SOURCE);
    assert_eq!(sample(20, true, None), SOURCE);
    assert_eq!(sample(1, true, Some(36)), SOURCE);
    assert_eq!(sample(1, false, Some(36)), SOURCE);
    assert_eq!(sample(8, true, Some(36)), SOURCE);
    assert_eq!(sample(1, true, Some(36)).width, 3200);
}

#[test]
fn uhd_requires_sustained_overload_at_the_lowest_filter_and_recovers_pixels_first() {
    let mut controller = Controller::default();
    let reduced = RenderSize {
        width: 3200,
        height: 1800,
    };
    let mut sample = |frames, ms| {
        simulate(
            &mut controller,
            Mode::Auto,
            fullscreen(),
            SOURCE,
            frames,
            ms,
        )
    };

    assert_eq!(sample(1, 1000), SOURCE);
    assert_eq!(sample(220, 10), SOURCE);
    // Two samples each for Quality -> Balanced -> Performance. Neither
    // filter change counts toward the resolution threshold.
    assert_eq!(sample(4, 200), SOURCE);
    assert_eq!(sample(8, 55), SOURCE);
    assert_eq!(sample(1, 55), reduced);
    assert_eq!(sample(200, 30), reduced);
    assert_eq!(sample(124, 10), reduced);
    assert_eq!(sample(5, 10), SOURCE);
    assert_eq!(
        controller.select_mode(Mode::Auto, fullscreen(), SOURCE, SOURCE, 0),
        Scaling::Performance
    );
}

#[test]
fn adaptive_size_does_not_leak_to_other_viewports_or_playback_sessions() {
    let mut controller = Controller::default();
    let full = fullscreen();
    assert_ne!(
        simulate(&mut controller, Mode::Auto, full, SOURCE, 20, 50),
        SOURCE
    );
    assert_eq!(controller.output_size(full, SOURCE, SOURCE, 1), SOURCE);
    assert_eq!(controller.output_size(full, SOURCE, TARGET, 0), TARGET);
    assert_eq!(
        controller.output_size(Playback::default(), SOURCE, SOURCE, 0),
        SOURCE
    );
    assert_eq!(
        controller.output_size(
            Playback {
                resizing: true,
                ..full
            },
            SOURCE,
            SOURCE,
            0
        ),
        SOURCE
    );
    assert_eq!(
        simulate(&mut controller, Mode::Auto, full, TARGET, 60, 50),
        TARGET
    );
}

#[test]
fn sustained_load_at_1800p_can_fall_further_and_recover_one_step_at_a_time() {
    let mut controller = Controller::default();
    let mut sample = |frames, gpu_ms| {
        simulate(
            &mut controller,
            Mode::Auto,
            fullscreen(),
            SOURCE,
            frames,
            gpu_ms,
        )
    };
    let medium = RenderSize {
        width: 3200,
        height: 1800,
    };
    let minimum = RenderSize {
        width: 1920,
        height: 1080,
    };
    assert_eq!(sample(9, 60), medium);
    assert_eq!(sample(8, 48), medium);
    assert_eq!(sample(1, 48), TARGET);
    assert_eq!(sample(100, 30), TARGET);
    assert_eq!(sample(100, 55), minimum);
    // 50% load looks low, but scaling 1080p to 1440p at this load
    // would exceed the recovery threshold.
    assert_eq!(sample(150, 20), minimum);
    assert_eq!(sample(135, 10), TARGET);
    assert_eq!(sample(125, 10), medium);
    assert_eq!(sample(125, 10), SOURCE);
}

#[test]
fn only_a_new_drop_with_measured_pressure_can_skip_an_intermediate_size() {
    let mut controller = Controller::default();
    let mut playback = fullscreen();
    let mut sample = |drops, frames, gpu_ms| {
        playback.drops = drops;
        simulate(
            &mut controller,
            Mode::Auto,
            playback,
            SOURCE,
            frames,
            gpu_ms,
        )
    };
    assert_eq!(sample(0, 1, 5), SOURCE);
    assert_eq!(sample(1, 1, 200), SOURCE);
    assert_eq!(sample(1, 10, 5), SOURCE);
    assert_eq!(sample(1, 6, 62), SOURCE);
    assert_eq!(sample(2, 1, 62), TARGET);
    assert_eq!(sample(2, 5, 60), TARGET);
}

#[test]
fn native_and_fixed_modes_and_untimed_frames_keep_all_pixels() {
    for (mode, playback) in [
        (Mode::Native, fullscreen()),
        (Mode::Fixed(Scaling::Performance), fullscreen()),
        (Mode::Legacy, fullscreen()),
        (
            Mode::Auto,
            Playback {
                budget: None,
                ..fullscreen()
            },
        ),
    ] {
        assert_eq!(
            simulate(&mut Controller::default(), mode, playback, SOURCE, 100, 80),
            SOURCE
        );
    }
}
