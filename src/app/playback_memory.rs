//! Release free glibc heap pages once after leaving playback, off the UI thread.
use std::time::Duration;

use gpui::{AppContext as _, Context};

use super::TinyApp;

const IDLE_DELAY: Duration = Duration::from_secs(2);

impl TinyApp {
    pub(super) fn schedule_playback_trim(&mut self, cx: &Context<Self>) {
        self.schedule_idle_work(cx, || {
            // SAFETY: glibc's process-wide, thread-safe allocator hint takes no
            // pointers and leaves all live allocations intact. It may do nothing.
            unsafe { libc::malloc_trim(0) };
        });
    }

    pub(super) fn schedule_idle_work(
        &mut self,
        cx: &Context<Self>,
        work: impl FnOnce() + Send + 'static,
    ) {
        // Let the page and its workers finish dropping. A quick replay cancels
        // pending work, but cannot interrupt a call already running in libc.
        let delay = cx.background_executor().timer(IDLE_DELAY);
        self.playback_trim.replace(cx.background_spawn(async move {
            delay.await;
            work();
        }));
    }
}
