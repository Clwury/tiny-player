use super::*;

#[test]
fn aborted_writes_never_wait_for_an_unsubmitted_or_previous_signal() {
    for value in [0, 2, 4] {
        let status = handoff_status(value, u64::MAX, || panic!("not a producer signal"));
        assert_eq!(status, Handoff::Unknown(None));
    }
}

#[test]
fn only_a_timed_out_probe_defers_destruction() {
    let timeout = || Some(ffi::VkResult_VK_TIMEOUT);
    let lost = || Some(ffi::VkResult_VK_ERROR_DEVICE_LOST);
    assert_eq!(handoff_status(1, 0, timeout), Handoff::Pending);
    assert_eq!(
        handoff_status(3, u64::MAX, timeout),
        Handoff::Unknown(timeout())
    );
    assert_eq!(handoff_status(3, 0, lost), Handoff::Unknown(lost()));
    assert_eq!(handoff_status(3, 0, || None), Handoff::Unknown(None));
    assert_eq!(
        handoff_status(3, 0, || Some(ffi::VkResult_VK_SUCCESS)),
        Handoff::Complete
    );
}

#[test]
fn reclaim_out_of_order_before_waiting_for_any_timeline() {
    let mut pending: VecDeque<_> = (0..MAX_PENDING + MAX_SLOTS).collect();
    let mut probes = Vec::new();
    let waits = collect(&mut pending, |id| {
        probes.push(*id);
        *id % 3 == 1
    });
    assert_eq!(probes, (0..MAX_PENDING + MAX_SLOTS).collect::<Vec<_>>());
    assert_eq!(waits, 0);
    assert_eq!(pending, [0, 2, 3, 5, 6, 8]);
    assert_eq!(collect(&mut pending, |_| false), 0);
    assert_eq!(collect(&mut pending, |_| true), 0);
    assert!(pending.is_empty());
}

#[test]
fn rapid_size_changes_wait_only_for_the_oldest_excess_timelines() {
    let mut pending = VecDeque::new();
    for end in (MAX_SLOTS..=30).step_by(MAX_SLOTS) {
        pending.extend(end - MAX_SLOTS..end);
        let waits = collect(&mut pending, |_| false);
        assert_eq!(waits, if end > MAX_PENDING { MAX_SLOTS } else { 0 });
        assert!(
            pending
                .iter()
                .copied()
                .eq(end.saturating_sub(MAX_PENDING)..end)
        );
    }
}
