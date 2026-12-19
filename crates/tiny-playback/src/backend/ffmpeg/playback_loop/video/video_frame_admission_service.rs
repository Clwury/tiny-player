use std::{
    sync::{atomic::AtomicBool, mpsc::Sender},
    time::Instant,
};

use crate::{
    backend::BackendEvent,
    render_host::{PlaybackSessionId, VideoOutputQueue},
};

use crate::backend::ffmpeg::playback_loop::output_gate::DecodeRecoveryPhase;

use super::video_frame_prepare_worker::PreparedVideoFrame;
use super::video_output_gate::{
    DecodedVideoAdmissionStatus, report_first_video_frame_presented,
    service_audio_clocked_decoded_video_frame, service_audio_clocked_drain_decoded_video_frame,
    service_video_clocked_decoded_video_frame,
};
use super::{
    AudioOutput, BufferedReporter, FfmpegControl, PlaybackOutputScheduler, PlaybackScheduler,
    PositionReporter, QueuedVideoFrame, SubtitlePipeline,
};

pub(super) fn admit_prepared_video_frame(
    context: PreparedVideoFrameAdmissionContext<'_>,
) -> std::result::Result<(), String> {
    let PreparedVideoFrame {
        generation,
        frame,
        timeline_nsecs,
        duration_nsecs,
        ..
    } = context.prepared_frame;
    log_prepared_video_frame_admission_entry(
        context.session_id,
        generation,
        context.decoded_video_frame_count,
        timeline_nsecs,
        duration_nsecs,
        *context.current_start_position_nsecs,
        context.audio_output.is_some(),
        context.output_scheduler,
    );
    if context
        .output_scheduler
        .decode_recovery_owns_video_admission()
    {
        let recovery_now = Instant::now();
        context.output_scheduler.check_decode_recovery_deadline(
            recovery_now,
            context.control,
            context.session_id,
        )?;
        let recovery_audio_snapshot = context
            .audio_output
            .and_then(|output| output.snapshot().ok());
        let recovery_media_clock_nsecs = recovery_audio_snapshot
            .map(|snapshot| snapshot.played_timeline_nsecs)
            .unwrap_or_else(|| context.scheduler.current_timeline_nsecs());
        let _ = context
            .output_scheduler
            .maybe_enter_decode_recovery_barrier(
                recovery_now,
                recovery_media_clock_nsecs,
                context.control,
                context.session_id,
            );
        let staged = context.output_scheduler.stage_decode_recovery_frame(
            QueuedVideoFrame::new(frame, timeline_nsecs, duration_nsecs),
            context.vo_queue.snapshot().queue_capacity,
            context.session_id,
        );
        debug_assert!(
            staged
                || matches!(
                    context.output_scheduler.decode_recovery_phase(),
                    Some(DecodeRecoveryPhase::DroppedForFallback)
                        | Some(DecodeRecoveryPhase::Failed)
                )
        );
        return Ok(());
    }
    if let Some(output) = context.audio_output {
        if service_audio_clocked_decoded_video_frame(
            context.output_scheduler,
            output,
            context.control,
            context.session_id,
            context.vo_queue,
            context.frame_presented,
            context.position_reporter,
            context.event_tx,
            context.subtitle_pipeline,
            context.buffered_reporter,
            frame,
            timeline_nsecs,
            duration_nsecs,
            context.current_start_position_nsecs,
        )? == DecodedVideoAdmissionStatus::Stop
        {
            return Ok(());
        }
    } else if service_video_clocked_decoded_video_frame(
        context.scheduler,
        context.control,
        context.output_scheduler,
        context.session_id,
        context.vo_queue,
        context.frame_presented,
        context.position_reporter,
        context.event_tx,
        context.subtitle_pipeline,
        context.buffered_reporter,
        frame,
        timeline_nsecs,
        duration_nsecs,
        context.current_start_position_nsecs,
        context.decoded_video_frame_count,
    ) == DecodedVideoAdmissionStatus::Stop
    {
        return Ok(());
    }
    Ok(())
}

/// Publish the retained source frame only after all video decoder output has
/// ended without a frame at or beyond the paused seek target.
pub(super) fn admit_paused_final_video_frame(
    context: PreparedVideoFrameAdmissionContext<'_>,
) -> bool {
    if context.control.should_interrupt()
        || !context.output_scheduler.restart_pending()
        || !context.output_scheduler.scheduled_video_queue.is_empty()
    {
        return false;
    }
    let prepared = context.prepared_frame;
    *context.current_start_position_nsecs = prepared.timeline_nsecs;
    context
        .subtitle_pipeline
        .reset_cues_for_position(prepared.timeline_nsecs);
    // The seek already reported the requested position. The retained frame
    // anchors the video clock and subtitles, but must not rewind that position.
    service_video_clocked_decoded_video_frame(
        context.scheduler,
        context.control,
        context.output_scheduler,
        context.session_id,
        context.vo_queue,
        context.frame_presented,
        &mut PositionReporter::disabled(),
        context.event_tx,
        context.subtitle_pipeline,
        context.buffered_reporter,
        prepared.frame,
        prepared.timeline_nsecs,
        prepared.duration_nsecs,
        context.current_start_position_nsecs,
        context.decoded_video_frame_count,
    );
    if context.output_scheduler.restart_pending() {
        return false;
    }
    if let Some(output) = context.audio_output {
        output.activate_current_audio_output(context.control);
    }
    report_first_video_frame_presented(context.session_id, context.event_tx);
    true
}

#[allow(clippy::too_many_arguments)]
fn log_prepared_video_frame_admission_entry(
    session_id: PlaybackSessionId,
    generation: u64,
    decoded_video_frame_count: u64,
    timeline_nsecs: u64,
    duration_nsecs: u64,
    current_start_position_nsecs: u64,
    has_audio_output: bool,
    output_scheduler: &PlaybackOutputScheduler,
) {
    let output_snapshot = output_scheduler.snapshot();
    if decoded_video_frame_count != 1
        && !output_snapshot.first_video_frame_pending
        && !output_snapshot.rebuffering
        && output_snapshot.queued_video_frames > 0
    {
        return;
    }

    tracing::debug!(
        session_id = ?session_id,
        generation,
        decoded_video_frame_count,
        timeline_nsecs,
        duration_nsecs,
        duration_ms = duration_nsecs as f64 / 1_000_000.0,
        current_start_position_nsecs,
        has_audio_output,
        output_state = ?output_snapshot.state,
        output_first_video_frame_pending = output_snapshot.first_video_frame_pending,
        output_rebuffering = output_snapshot.rebuffering,
        queued_video_frames = output_snapshot.queued_video_frames,
        queued_video_ms = output_snapshot.queued_video_duration_nsecs as f64 / 1_000_000.0,
        queued_video_range = ?output_snapshot.queued_video_range_nsecs,
        queued_video_forward_ms = ?output_snapshot
            .queued_video_forward_nsecs
            .map(|duration| duration as f64 / 1_000_000.0),
        queued_video_largest_gap_ms = ?output_snapshot
            .queued_video_largest_gap_nsecs
            .map(|gap| gap as f64 / 1_000_000.0),
        pending_start_audio_frames = output_snapshot.pending_start_audio_frames,
        pending_start_audio_ms = output_snapshot.pending_start_audio_nsecs as f64 / 1_000_000.0,
        output_rebuffer_anchor = ?output_snapshot.video_output_rebuffer_anchor,
        video_bootstrap_after_seek = output_snapshot.video_bootstrap_after_seek,
        "admitting prepared FFmpeg video frame into output gate"
    );
}

pub(super) struct PreparedVideoFrameAdmissionContext<'a> {
    pub(super) prepared_frame: PreparedVideoFrame,
    pub(super) decoded_video_frame_count: u64,
    pub(super) scheduler: &'a mut PlaybackScheduler,
    pub(super) audio_output: Option<&'a AudioOutput>,
    pub(super) output_scheduler: &'a mut PlaybackOutputScheduler,
    pub(super) buffered_reporter: &'a mut BufferedReporter,
    pub(super) control: &'a FfmpegControl,
    pub(super) session_id: PlaybackSessionId,
    pub(super) event_tx: &'a Sender<BackendEvent>,
    pub(super) vo_queue: &'a VideoOutputQueue,
    pub(super) frame_presented: &'a AtomicBool,
    pub(super) position_reporter: &'a mut PositionReporter,
    pub(super) subtitle_pipeline: &'a mut SubtitlePipeline,
    pub(super) current_start_position_nsecs: &'a mut u64,
}

pub(super) fn admit_drained_prepared_video_frame(
    context: DrainedPreparedVideoFrameAdmissionContext<'_>,
) -> std::result::Result<(), String> {
    let generation = context.prepared_frame.generation;
    let timeline_nsecs = context.prepared_frame.timeline_nsecs;
    let duration_nsecs = context.prepared_frame.duration_nsecs;
    log_prepared_video_frame_admission_entry(
        context.session_id,
        generation,
        context.decoded_video_frame_count,
        timeline_nsecs,
        duration_nsecs,
        *context.current_start_position_nsecs,
        context.audio_output.is_some(),
        context.output_scheduler,
    );
    let PreparedVideoFrame {
        frame,
        timeline_nsecs,
        duration_nsecs,
        ..
    } = context.prepared_frame;
    if context
        .output_scheduler
        .decode_recovery_owns_video_admission()
    {
        let recovery_now = Instant::now();
        context.output_scheduler.check_decode_recovery_deadline(
            recovery_now,
            context.control,
            context.session_id,
        )?;
        let recovery_audio_snapshot = context
            .audio_output
            .and_then(|output| output.snapshot().ok());
        let recovery_media_clock_nsecs = recovery_audio_snapshot
            .map(|snapshot| snapshot.played_timeline_nsecs)
            .unwrap_or_else(|| context.scheduler.current_timeline_nsecs());
        let _ = context
            .output_scheduler
            .maybe_enter_decode_recovery_barrier(
                recovery_now,
                recovery_media_clock_nsecs,
                context.control,
                context.session_id,
            );
        let staged = context.output_scheduler.stage_decode_recovery_frame(
            QueuedVideoFrame::new(frame, timeline_nsecs, duration_nsecs),
            context.vo_queue.snapshot().queue_capacity,
            context.session_id,
        );
        debug_assert!(
            staged
                || matches!(
                    context.output_scheduler.decode_recovery_phase(),
                    Some(DecodeRecoveryPhase::DroppedForFallback)
                        | Some(DecodeRecoveryPhase::Failed)
                )
        );
        return Ok(());
    }
    if let Some(output) = context.audio_output {
        let _ = service_audio_clocked_drain_decoded_video_frame(
            context.output_scheduler,
            context.scheduler,
            output,
            context.control,
            context.session_id,
            context.vo_queue,
            context.frame_presented,
            context.position_reporter,
            context.event_tx,
            context.subtitle_pipeline,
            context.buffered_reporter,
            frame,
            timeline_nsecs,
            duration_nsecs,
        )?;
    } else {
        let _ = service_video_clocked_decoded_video_frame(
            context.scheduler,
            context.control,
            context.output_scheduler,
            context.session_id,
            context.vo_queue,
            context.frame_presented,
            context.position_reporter,
            context.event_tx,
            context.subtitle_pipeline,
            context.buffered_reporter,
            frame,
            timeline_nsecs,
            duration_nsecs,
            context.current_start_position_nsecs,
            context.decoded_video_frame_count,
        );
    }
    Ok(())
}

pub(super) struct DrainedPreparedVideoFrameAdmissionContext<'a> {
    pub(super) prepared_frame: PreparedVideoFrame,
    pub(super) decoded_video_frame_count: u64,
    pub(super) scheduler: &'a mut PlaybackScheduler,
    pub(super) audio_output: Option<&'a AudioOutput>,
    pub(super) output_scheduler: &'a mut PlaybackOutputScheduler,
    pub(super) buffered_reporter: &'a mut BufferedReporter,
    pub(super) control: &'a FfmpegControl,
    pub(super) session_id: PlaybackSessionId,
    pub(super) event_tx: &'a Sender<BackendEvent>,
    pub(super) vo_queue: &'a VideoOutputQueue,
    pub(super) frame_presented: &'a AtomicBool,
    pub(super) position_reporter: &'a mut PositionReporter,
    pub(super) subtitle_pipeline: &'a mut SubtitlePipeline,
    pub(super) current_start_position_nsecs: &'a mut u64,
}
