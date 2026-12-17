use super::*;

#[cfg(target_os = "linux")]
#[test]
fn busy_inputs_keep_their_leases_and_only_the_oldest_can_force_a_wait() {
    let mut pending = VecDeque::new();
    for id in 1..=2 {
        assert_eq!(collect_inputs(&mut pending, Some(id), |_| false), None);
    }
    // Idle polling must never force a wait, even at the limit.
    assert_eq!(collect_inputs(&mut pending, None, |_| false), None);
    assert_eq!(pending, [1, 2]);
    for id in 3..=32 {
        let wait = collect_inputs(&mut pending, Some(id), |_| false);
        assert_eq!(wait, Some(id - 2));
        assert_eq!(pending, [id - 1, id]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn idle_planes_are_reclaimed_out_of_order_before_applying_backpressure() {
    let mut pending = VecDeque::from([1, 2]);
    let mut polls = Vec::new();
    let wait = collect_inputs(&mut pending, Some(3), |input| {
        polls.push(*input);
        *input == 2
    });
    assert_eq!(polls, [1, 2], "do not poll the new submission");
    assert_eq!(wait, None);
    assert_eq!(pending, [1, 3]);
    assert_eq!(collect_inputs(&mut pending, None, |_| true), None);
    assert!(pending.is_empty());
}

#[test]
fn va_driver_chroma_fourcc_aliases_use_the_same_component_layout() {
    for (format, aliases, expected) in [
        (RawVideoFormat::Nv12, [*b"GR88", *b"RG88"], c"rg8"),
        (RawVideoFormat::P010Le, [*b"GR32", *b"RG32"], c"rg16"),
    ] {
        for alias in aliases {
            assert_eq!(
                plane_format_name(format, 1, u32::from_le_bytes(alias)).unwrap(),
                expected
            );
        }
    }
    assert!(plane_format_name(RawVideoFormat::Nv12, 1, u32::from_le_bytes(*b"R8  ")).is_err());
}

fn descriptor() -> ffmpeg_vulkan::AVDRMFrameDescriptor {
    let mut descriptor: ffmpeg_vulkan::AVDRMFrameDescriptor = unsafe { mem::zeroed() };
    descriptor.nb_objects = 1;
    descriptor.objects[0].fd = 5;
    descriptor.objects[0].size = 4096;
    descriptor.nb_layers = 2;
    for layer in &mut descriptor.layers[..2] {
        layer.nb_planes = 1;
        layer.planes[0].pitch = 64;
    }
    descriptor
}

#[test]
fn shared_dma_buf_objects_are_valid_and_invalid_plane_references_are_rejected() {
    let mut descriptor = descriptor();
    validate_descriptor(&descriptor, 2).unwrap();
    descriptor.layers[1].planes[0].object_index = 1;
    assert!(validate_descriptor(&descriptor, 2).is_err());
    descriptor.layers[1].planes[0].object_index = -1;
    assert!(validate_descriptor(&descriptor, 2).is_err());
}

#[test]
fn malformed_dma_buf_counts_and_layouts_are_rejected_before_import() {
    let mut invalid = descriptor();
    invalid.nb_objects = 5;
    assert!(validate_descriptor(&invalid, 2).is_err());
    invalid = descriptor();
    invalid.nb_layers = -1;
    assert!(validate_descriptor(&invalid, 2).is_err());
    invalid = descriptor();
    invalid.layers[0].nb_planes = 2;
    assert!(validate_descriptor(&invalid, 2).is_err());
    invalid = descriptor();
    invalid.layers[0].planes[0].pitch = 0;
    assert!(validate_descriptor(&invalid, 2).is_err());
    invalid = descriptor();
    invalid.objects[0].fd = -1;
    assert!(validate_descriptor(&invalid, 2).is_err());
}

#[test]
#[cfg(unix)]
fn missing_dma_buf_size_is_queried_without_closing_the_exported_fd() {
    use std::os::fd::AsRawFd;
    let file = tempfile::tempfile().unwrap();
    file.set_len(8192).unwrap();
    assert_eq!(dma_buf_size(file.as_raw_fd(), 0).unwrap(), 8192);
    assert_eq!(file.metadata().unwrap().len(), 8192);
    assert_eq!(dma_buf_size(-1, 4096).unwrap(), 4096);
    file.set_len(0).unwrap();
    assert!(dma_buf_size(file.as_raw_fd(), 0).is_err());
}

#[test]
fn linear_dma_buf_requires_the_last_row_to_fit_without_arithmetic_overflow() {
    let mut memory: ffi::pl_shared_mem = unsafe { mem::zeroed() };
    memory.offset = 4;
    memory.stride_w = 16;
    memory.size = 4 + 16 + 12;
    validate_plane(&memory, 12, 2).unwrap();
    assert!(validate_plane(&memory, 17, 1).is_err());
    assert!(validate_plane(&memory, 12, 0).is_err());
    memory.size -= 1;
    assert!(validate_plane(&memory, 12, 2).is_err());
    memory.size = usize::MAX;
    memory.stride_w = usize::MAX;
    assert!(validate_plane(&memory, 12, 2).is_err());
    assert!(validate_plane(&memory, 12, 3).is_err());
}

#[test]
fn tiled_layouts_require_valid_offsets_and_pitch_without_assuming_linear_rows() {
    let mut memory: ffi::pl_shared_mem = unsafe { mem::zeroed() };
    memory.drm_format_mod = 1;
    memory.stride_w = 16;
    memory.size = 1024;
    validate_plane(&memory, 32, 128).unwrap();
    memory.offset = memory.size;
    assert!(validate_plane(&memory, 32, 128).is_err());
    memory.offset = 0;
    memory.stride_w = 0;
    assert!(validate_plane(&memory, 32, 128).is_err());
}
