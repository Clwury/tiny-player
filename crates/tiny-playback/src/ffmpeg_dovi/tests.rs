use super::*;

fn extension_blocks() -> (Vec<u8>, AvDoviMetadataHeader) {
    // Include padding and start on an odd address. The first block is
    // unrelated to luminance, the second is L1.
    let offset = mem::size_of::<AvDoviMetadataHeader>() + 1;
    let stride = mem::size_of::<AVDOVIDmData>() + 8;
    let header = AvDoviMetadataHeader {
        header_offset: 0,
        mapping_offset: 0,
        color_offset: 0,
        ext_block_offset: offset,
        ext_block_size: stride,
        num_ext_blocks: 2,
    };
    let mut bytes = vec![0; offset + 2 * stride];
    bytes[offset] = 5;
    bytes[offset + stride] = 1;
    let l1 = offset + stride + mem::offset_of!(AVDOVIDmData, __bindgen_anon_1);
    for (i, code) in [2u16, 3383, 819].into_iter().enumerate() {
        bytes[l1 + 2 * i..l1 + 2 * i + 2].copy_from_slice(&code.to_ne_bytes());
    }
    (bytes, header)
}

#[test]
fn level1_respects_ffmpeg_block_stride_and_actual_count() {
    let (bytes, mut header) = extension_blocks();
    let l1 = level1_from_blocks(&bytes, header).unwrap();
    assert_eq!((l1.min_pq, l1.max_pq, l1.avg_pq), (2, 3383, 819));
    header.num_ext_blocks = 1;
    assert!(level1_from_blocks(&bytes, header).is_none());
}

#[test]
fn invalid_extension_ranges_do_not_read_past_side_data() {
    let (bytes, header) = extension_blocks();
    assert!(level1_from_blocks(&bytes[..bytes.len() - 1], header).is_none());
    for invalid in [
        AvDoviMetadataHeader {
            num_ext_blocks: -1,
            ..header
        },
        AvDoviMetadataHeader {
            num_ext_blocks: 33,
            ..header
        },
        AvDoviMetadataHeader {
            ext_block_offset: usize::MAX,
            ..header
        },
        AvDoviMetadataHeader {
            ext_block_size: usize::MAX,
            ..header
        },
        AvDoviMetadataHeader {
            ext_block_size: 0,
            ..header
        },
    ] {
        assert!(level1_from_blocks(&bytes, invalid).is_none());
    }
}
