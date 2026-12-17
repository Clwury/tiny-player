//! libplacebo polls existing timestamp queries without waiting. Each pass
//! reports a history for its shader signature, potentially from earlier frames.
use std::{
    ffi::{CStr, c_void},
    time::{Duration, Instant},
};

use super::{Path, ffi};

pub(super) struct Pass {
    interval: Duration,
    index: i32,
    signature: u64,
    description: String,
    samples: i32,
    last_ns: u64,
    average_ns: u64,
}

// Intervals between callbacks include CPU work and waits for earlier GPU
// passes. They are independent of the shader's asynchronous execution times.
pub(super) struct Capture<'a> {
    pub since: Instant,
    pub passes: Option<&'a mut Vec<Pass>>,
    pub total: Option<Duration>,
}

impl Pass {
    pub(super) fn log(&self, path: Path, pts_ns: Option<u64>) {
        tracing::debug!(
            input = path.input, output = path.output, color = ?path.color,
            size = ?path.size, observed_pts_ns = ?pts_ns,
            pass = self.index, signature = self.signature, shader = self.description,
            callback_interval_ms = self.interval.as_nanos() as f64 / 1e6,
            samples = self.samples,
            gpu_last_ms = (self.samples > 0).then_some(self.last_ns as f64 / 1e6),
            gpu_average_ms = (self.samples > 0).then_some(self.average_ns as f64 / 1e6),
            "libplacebo GPU pass timings"
        );
    }
}

pub(super) unsafe extern "C" fn collect(priv_: *mut c_void, info: *const ffi::pl_render_info) {
    unsafe {
        let capture = &mut *priv_.cast::<Capture<'_>>();
        let pass = (*info).pass;
        // Missing timestamps on any pass make the sum unsuitable for
        // promotion. The asynchronous values never require a GPU wait.
        capture.total = if (*pass).num_samples > 0 && (*pass).last > 0 {
            capture
                .total
                .and_then(|t| t.checked_add(Duration::from_nanos((*pass).last)))
        } else {
            None
        };
        let Some(passes) = &mut capture.passes else {
            return;
        };
        let now = Instant::now();
        let interval = now.duration_since(capture.since);
        capture.since = now;
        let shader = (*pass).shader;
        let description = if shader.is_null() || (*shader).description.is_null() {
            String::new()
        } else {
            CStr::from_ptr((*shader).description)
                .to_string_lossy()
                .into_owned()
        };
        // Only the first num_samples entries in pass.samples are initialized.
        // Read the scalar fields directly and never copy the whole C struct.
        passes.push(Pass {
            interval,
            index: (*info).index,
            signature: (*pass).signature,
            description,
            samples: (*pass).num_samples,
            last_ns: (*pass).last,
            average_ns: (*pass).average,
        });
    }
}
