use super::*;
use crate::player::backend::test_support::{FakeState, adapter};
use gpui::{Entity, TestAppContext, VisualTestContext, point, size};
use std::{cell::RefCell, rc::Rc};
use tiny_playback::{BackendEvent, BgraImage};

fn attach_video(page: &Entity<PlaybackPage>, cx: &mut VisualTestContext) -> Rc<RefCell<FakeState>> {
    let state = Rc::new(RefCell::new(FakeState::default()));
    page.update(cx, |page, cx| {
        page.video = adapter(state.clone(), true);
        page.reset_fullscreen_controls();
        page.presentation.frame.source_size = Some(RenderSize {
            width: 2,
            height: 1,
        });
        page.presentation.frame.viewport_bounds =
            Some(Bounds::new(point(px(0.), px(0.)), size(px(640.), px(360.))));
        state
            .borrow_mut()
            .frames
            .push_back(BgraImage::new(vec![0; 8], 2, 1).unwrap());
        cx.notify();
    });
    cx.run_until_parked();
    state
}

#[gpui::test]
fn repeated_wakes_and_hidden_position_do_not_redraw_but_visible_changes_do(
    cx: &mut TestAppContext,
) {
    let (page, cx) = test_support::playback_window(cx);
    let state = attach_video(&page, cx);
    let initial = page.read_with(cx, |page, _| page.presentation.frame.redraws.draws);
    let wake = state.borrow().wakeup.clone().unwrap();
    state.borrow_mut().events.push(BackendEvent::new(
        Default::default(),
        BackendEventKind::PositionChanged(70.),
    ));
    wake.try_send(()).unwrap();
    assert!(wake.try_send(()).unwrap_err().is_full());
    cx.run_until_parked();
    cx.executor().advance_clock(CONTROL_POLL_INTERVAL);
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert_eq!(page.session.timeline().position, Some(70.));
        assert_eq!(page.presentation.frame.redraws.draws, initial);
    });
    state
        .borrow_mut()
        .frames
        .push_back(BgraImage::new(vec![1; 8], 2, 1).unwrap());
    wake.try_send(()).unwrap();
    cx.run_until_parked();
    let next = page.read_with(cx, |page, _| {
        assert!(page.presentation.frame.redraws.draws > initial);
        page.presentation.frame.redraws.draws
    });
    state.borrow_mut().events.push(BackendEvent::new(
        Default::default(),
        BackendEventKind::CacheStateChanged(PlaybackCacheState {
            paused_for_cache: true,
            ..Default::default()
        }),
    ));
    cx.executor().advance_clock(CONTROL_POLL_INTERVAL);
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.session.timeline().paused_for_cache);
        assert!(page.presentation.frame.redraws.draws > next);
    });
}

#[gpui::test]
fn paused_page_accepts_late_frames_restarts_polling_for_seek_and_stops_on_back(
    cx: &mut TestAppContext,
) {
    let (page, cx) = test_support::playback_window(cx);
    let state = attach_video(&page, cx);
    page.update(cx, |page, cx| page.toggle_playback_pause_command(cx));
    cx.run_until_parked();
    let paused = state.borrow().operations.len();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(state.borrow().operations.len(), paused);
    let old = page.read_with(cx, |page, _| page.presentation.frame.current_id());
    let wake = state.borrow().wakeup.clone().unwrap();
    state
        .borrow_mut()
        .frames
        .push_back(BgraImage::new(vec![2; 8], 2, 1).unwrap());
    wake.try_send(()).unwrap();
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.session.timeline().paused);
        assert_ne!(page.presentation.frame.current_id(), old);
    });
    cx.update(|window, cx| {
        page.update(cx, |page, cx| {
            page.seek_to_position(86., window, cx);
        })
    });
    cx.run_until_parked();
    assert!(wake.is_closed());
    state.borrow_mut().events.push(BackendEvent::new(
        Default::default(),
        BackendEventKind::PlaybackRestart,
    ));
    cx.executor().advance_clock(CONTROL_POLL_INTERVAL);
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.session.timeline().pending_seek_position.is_none());
    });
    let latest = state.borrow().wakeup.clone().unwrap();
    cx.update(|window, cx| page.update(cx, |page, cx| page.back_to_detail(window, cx)));
    cx.run_until_parked();
    assert!(latest.is_closed());
}

#[gpui::test]
fn control_poll_updates_subtitles_and_visible_progress_without_new_video(cx: &mut TestAppContext) {
    let (page, cx) = test_support::playback_window(cx);
    let state = attach_video(&page, cx);
    for kind in [
        BackendEventKind::SubtitleChanged(Some(BackendSubtitleCue {
            text: "Next line".into(),
            bitmaps: Vec::new(),
            start_nsecs: 0,
            end_nsecs: 90_000_000_000,
        })),
        BackendEventKind::PositionChanged(71.),
    ] {
        let (draws, frames) = page.read_with(cx, |page, _| {
            let stats = &page.presentation.frame.redraws;
            (stats.draws, stats.frames)
        });
        state
            .borrow_mut()
            .events
            .push(BackendEvent::new(Default::default(), kind));
        cx.executor().advance_clock(CONTROL_POLL_INTERVAL);
        cx.run_until_parked();
        page.update(cx, |page, _| {
            let stats = &page.presentation.frame.redraws;
            assert!(stats.draws > draws);
            assert_eq!(stats.frames, frames);
            page.presentation.fullscreen.controls_visible = true;
        });
    }
}
