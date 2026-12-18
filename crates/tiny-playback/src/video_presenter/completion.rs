//! Keep a submitted frame off the presentation channel until the destination
//! can sample it. Only the render worker owns these jobs and their inputs.
use super::*;

pub(super) struct Submission {
    pub(super) frame: PresentedFrame,
    // Only a new Linux slot retains a decoded frame. Keep this cold path
    // out of the size of every regular render result.
    #[cfg(target_os = "linux")]
    retry: Option<Box<VideoRenderRequest>>,
}

impl Submission {
    pub(super) fn ready(frame: PresentedFrame) -> Self {
        Self {
            frame,
            #[cfg(target_os = "linux")]
            retry: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn dma_buf(frame: crate::DmaBufFrame, request: VideoRenderRequest) -> Self {
        Self {
            retry: frame.imported.then(|| Box::new(request)),
            frame: PresentedFrame::DmaBuf(frame),
        }
    }
}

pub(super) struct Completion {
    generation: u64,
    pts: Option<FramePts>,
    #[cfg(not(target_os = "macos"))]
    path: timing::Path,
    #[cfg(target_os = "macos")]
    input: macos::RenderInput,
    started: Instant,
    #[cfg(not(target_os = "macos"))]
    timing: RenderTiming,
    result: Result<Submission>,
    #[cfg(target_os = "linux")]
    suspended: Option<Instant>,
}

impl Completion {
    #[cfg(target_os = "macos")]
    pub(super) fn render(request: VideoRenderRequest, renderer: &mut macos::Renderer) -> Self {
        let generation = request.generation;
        let pts = request.frame.pts;
        let started = Instant::now();
        let (input, result) = renderer.render(request);
        Self {
            generation,
            pts,
            started,
            input,
            result: result.map(Submission::ready),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn render(
        request: VideoRenderRequest,
        number: u64,
        mapper: &mut Option<LibplaceboToneMapper>,
        fallback: &mut HashSet<VulkanDirectFallbackKey>,
    ) -> Self {
        let (input, color) = match &request.frame.pixels {
            FramePixels::Bgra8(_) => ("BGRA", None),
            FramePixels::RawVideo(raw) => ("CPU YUV", Some(raw.color)),
            FramePixels::DmaBufVideo(buf) => ("DRM PRIME", Some(buf.color)),
            FramePixels::VulkanVideo(vk) => ("Vulkan", Some(vk.color)),
        };
        let path = timing::Path {
            source: request.frame.size,
            size: request.output_size,
            input,
            color,
            output: "failed",
        };
        let generation = request.generation;
        let pts = request.frame.pts;
        let started = Instant::now();
        let mut timing = RenderTiming::new(started, number);
        let result = render_video_frame(mapper, fallback, request, &mut timing);
        Self {
            generation,
            pts,
            path,
            started,
            timing,
            result,
            #[cfg(target_os = "linux")]
            suspended: None,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn suspend(&mut self) {
        self.suspended = Some(Instant::now());
    }

    #[cfg(target_os = "linux")]
    pub(super) fn awaiting_import(&self) -> bool {
        self.result
            .as_ref()
            .is_ok_and(|submission| submission.retry.is_some())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn poll_import(
        &mut self,
        mapper: &mut Option<LibplaceboToneMapper>,
        fallback: &mut HashSet<VulkanDirectFallbackKey>,
    ) -> bool {
        if let Some(since) = self.suspended.take() {
            self.timing.exclude_idle(since.elapsed());
        }
        let Ok(Submission {
            frame: PresentedFrame::DmaBuf(frame),
            retry,
        }) = &mut self.result
        else {
            return true;
        };
        if !frame.imported {
            return true;
        }
        self.timing.enter(Stage::OutputImport);
        match frame.target.poll_import() {
            Ok(false) => return false,
            Ok(true) => {}
            Err(error) => {
                if let Some(mapper) = mapper {
                    mapper.fail_import(frame.epoch, error);
                }
                self.timing.enter(Stage::Other);
                // Move the original planes back to the CPU fallback path. This
                // also works for a paused first frame with no future requests.
                let request = *retry.take().expect("first import must retain its input");
                self.result = render_bgra_frame(mapper, fallback, request, &mut self.timing)
                    .map(|image| Submission::ready(PresentedFrame::Bgra(image)));
            }
        }
        true
    }

    pub(super) fn publish(
        self,
        state: &VideoRenderState,
        results: &mpsc::Sender<VideoRenderResult>,
        queue: &VideoOutputQueue,
        #[cfg(not(target_os = "macos"))] stats: &mut RenderStats,
    ) -> bool {
        #[cfg(not(target_os = "macos"))]
        let mut path = self.path;
        let frame = self
            .result
            .map(|submission| submission.frame)
            .map_err(|error| error.to_string());
        let end = Instant::now();
        #[cfg(not(target_os = "macos"))]
        if let Ok(frame) = &frame {
            path.output = frame.output_name();
            #[cfg(target_os = "linux")]
            if let PresentedFrame::DmaBuf(frame) = frame {
                path.size = frame.size;
            }
        }
        state.finish_render(
            #[cfg(target_os = "macos")]
            end.duration_since(self.started),
            #[cfg(not(target_os = "macos"))]
            self.timing.active_duration(self.started, end),
            self.pts,
            #[cfg(target_os = "macos")]
            self.input,
            #[cfg(not(target_os = "macos"))]
            path.input,
            frame.as_ref().ok(),
        );
        if results
            .send(VideoRenderResult {
                generation: self.generation,
                pts: self.pts,
                frame,
            })
            .is_err()
        {
            state.consume_ready_result();
            return false;
        }
        queue.wake_presenter();
        #[cfg(not(target_os = "macos"))]
        stats.record(self.timing, end, path, self.pts.map(|pts| pts.nsecs));
        true
    }
}
