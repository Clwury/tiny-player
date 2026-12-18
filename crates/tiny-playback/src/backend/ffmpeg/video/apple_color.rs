//! Resolve color in decode order before presentation can discard late frames.
use crate::{
    dovi::DoviFrameMetadata,
    ffmpeg_dovi::{FfmpegDoviMetadata, av_q2d, hdr_peak},
};
use anyhow::{Context, Result, bail, ensure};
use dolby_vision::rpu::{
    dovi_rpu::DoviRpu,
    extension_metadata::blocks::ExtMetadataBlock,
    profiles::{DoviProfile, profile5::Profile5},
    rpu_data_mapping::{DoviMappingMethod, RpuDataMapping},
    vdr_dm_data::VdrDmData,
};
use ffmpeg_sys_next as ffi;
use std::sync::Arc;
use tiny_video_color::{DoviCurve, DoviTransform, Primaries, Transfer, VideoColor, pq_nits};

#[derive(Default)]
pub(super) struct ColorState {
    mappings: [Option<Box<RpuDataMapping>>; 16],
    previous_color: Option<Box<VdrDmData>>,
}

impl ColorState {
    pub(super) fn picture(
        &mut self,
        frame: &ffi::AVFrame,
        stream_p5: bool,
        raw: Option<&DoviFrameMetadata>,
        ff: Option<&FfmpegDoviMetadata>,
    ) -> Result<VideoColor> {
        use ffi::{AVChromaLocation::*, AVColorPrimaries::*, AVColorTransferCharacteristic::*};
        let p5 = stream_p5
            || raw.is_some_and(DoviFrameMetadata::is_profile5)
            || ff.is_some_and(FfmpegDoviMetadata::is_profile5);
        let transfer = match frame.color_trc {
            _ if p5 => Transfer::Pq,
            AVCOL_TRC_SMPTE2084 => Transfer::Pq,
            AVCOL_TRC_ARIB_STD_B67 => Transfer::Hlg,
            _ => Transfer::Sdr,
        };
        let primaries = match frame.color_primaries {
            _ if p5 => Primaries::Bt2020,
            AVCOL_PRI_BT2020 => Primaries::Bt2020,
            AVCOL_PRI_SMPTE432 => Primaries::DisplayP3,
            AVCOL_PRI_UNSPECIFIED if transfer != Transfer::Sdr => Primaries::Bt2020,
            _ => Primaries::Bt709,
        };
        let matrix = if frame.colorspace == ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED
            && primaries == Primaries::Bt2020
        {
            ffi::SWS_CS_BT2020
        } else {
            super::sdr_matrix(frame)
        };
        let mut color = VideoColor {
            transfer,
            primaries,
            kr_kb: match matrix {
                ffi::SWS_CS_BT2020 => [0.2627, 0.0593],
                ffi::SWS_CS_ITU709 => [0.2126, 0.0722],
                ffi::SWS_CS_SMPTE240M => [0.212, 0.087],
                ffi::SWS_CS_FCC => [0.30, 0.11],
                _ => [0.299, 0.114],
            },
            chroma_offset: match frame.chroma_location {
                AVCHROMA_LOC_LEFT => [0.5, 0.],
                AVCHROMA_LOC_TOPLEFT => [0.5, 0.5],
                AVCHROMA_LOC_TOP => [0., 0.5],
                AVCHROMA_LOC_BOTTOMLEFT => [0.5, -0.5],
                AVCHROMA_LOC_BOTTOM => [0., -0.5],
                _ => [0., 0.],
            },
            visible: [frame.width as u32, frame.height as u32],
            peak_nits: hdr_peak(frame).unwrap_or(1000.),
            dovi: None,
        };
        if p5 {
            let (transform, peak) = match ff.filter(|x| x.is_profile5()).map(from_ffmpeg) {
                Some(Ok(result)) => result,
                Some(Err(e)) if raw.is_none() => return Err(e),
                _ => self.resolve_packet_rpu(raw.context("Dolby Vision Profile 5 缺少 RPU")?)?,
            };
            ensure!(
                transform.valid(),
                "Dolby Vision Profile 5 重塑曲线或矩阵无效"
            );
            color.dovi = Some(Arc::new(transform));
            if let Some(peak) = peak {
                color.peak_nits = peak;
            }
        } else if transfer == Transfer::Pq {
            // Compatible Profile 7/8 PQ base layer. Respect scene luminance
            // without running an IPT transform on ordinary Y'CbCr samples.
            if let Some(peak) = ff.and_then(ff_peak).or_else(|| {
                raw.and_then(|m| m.parse_rpu().ok())
                    .and_then(|r| raw_peak(&r))
            }) {
                color.peak_nits = peak;
            }
        }
        Ok(color)
    }

    fn resolve_packet_rpu(
        &mut self,
        raw: &DoviFrameMetadata,
    ) -> Result<(DoviTransform, Option<f32>)> {
        let mut rpu = raw.parse_rpu()?;
        let peak = raw_peak(&rpu);
        let h = &rpu.header;
        ensure!(
            h.bl_bit_depth_minus8 == 2
                && h.coefficient_log2_denom <= 32
                && h.coefficient_data_type <= 1,
            "无效的 Profile 5 RPU 位深或系数精度"
        );
        let id = if let Some(mapping) = rpu.rpu_data_mapping.take() {
            let id = usize::try_from(mapping.vdr_rpu_id)?;
            *self.mappings.get_mut(id).context("无效的 RPU ID")? = Some(Box::new(mapping));
            id
        } else {
            ensure!(h.use_prev_vdr_rpu_flag, "RPU 缺少重塑参数");
            usize::try_from(h.prev_vdr_rpu_id)?
        };
        let mapping = self
            .mappings
            .get(id)
            .and_then(Option::as_deref)
            .context("RPU 引用了不存在的重塑参数")?;
        if let Some(color) = rpu.vdr_dm_data.take().filter(|c| !c.compressed) {
            self.previous_color = Some(Box::new(color));
        }
        let c = self
            .previous_color
            .get_or_insert_with(|| Box::new(Profile5::dm_data()));
        let mut transform = with_matrices(
            [
                c.ycc_to_rgb_offset0,
                c.ycc_to_rgb_offset1,
                c.ycc_to_rgb_offset2,
            ]
            .map(|x| x as f32 / 268435456.),
            [
                c.ycc_to_rgb_coef0,
                c.ycc_to_rgb_coef1,
                c.ycc_to_rgb_coef2,
                c.ycc_to_rgb_coef3,
                c.ycc_to_rgb_coef4,
                c.ycc_to_rgb_coef5,
                c.ycc_to_rgb_coef6,
                c.ycc_to_rgb_coef7,
                c.ycc_to_rgb_coef8,
            ]
            .map(|x| x as f32 / 8192.),
            [
                c.rgb_to_lms_coef0,
                c.rgb_to_lms_coef1,
                c.rgb_to_lms_coef2,
                c.rgb_to_lms_coef3,
                c.rgb_to_lms_coef4,
                c.rgb_to_lms_coef5,
                c.rgb_to_lms_coef6,
                c.rgb_to_lms_coef7,
                c.rgb_to_lms_coef8,
            ]
            .map(|x| x as f32 / 16384.),
        );
        let scale = 2.0f64.powi(-(h.coefficient_log2_denom as i32));
        let coeff = |int: Option<&i64>, fraction: Option<&u64>| -> Result<f32> {
            let frac = *fraction.context("缺少 RPU 系数")?;
            Ok(if h.coefficient_data_type == 0 {
                (*int.context("缺少 RPU 整数系数")? as f64 + frac as f64 * scale) as f32
            } else {
                f32::from_bits(frac as u32)
            })
        };
        for (out, src) in transform.curves.iter_mut().zip(&mapping.curves) {
            let count = segments(out, src.pivots.len())?;
            let mut pivot = 0u32;
            for (dst, value) in out.pivots.iter_mut().zip(&src.pivots) {
                pivot += u32::from(*value);
                *dst = pivot as f32 / 1024.;
            }
            for (i, seg) in out.pieces[..count].iter_mut().enumerate() {
                match src.mapping_idc {
                    DoviMappingMethod::Polynomial => {
                        let p = src.polynomial.as_ref().context("缺少 RPU 多项式")?;
                        let order = *p.poly_order_minus1.get(i).context("无多项式阶数")? as usize;
                        ensure!(order < 2, "不支持的多项式阶数");
                        for (j, dst) in seg.coeff.iter_mut().enumerate().take(order + 2) {
                            *dst = coeff(
                                p.poly_coef_int.get(i).and_then(|a| a.get(j)),
                                p.poly_coef.get(i).and_then(|a| a.get(j)),
                            )?;
                        }
                    }
                    DoviMappingMethod::MMR => {
                        let p = src.mmr.as_ref().context("缺少 MMR 参数")?;
                        let order = *p.mmr_order_minus1.get(i).context("无 MMR 阶数")?;
                        ensure!(order < 3, "不支持的 MMR 阶数");
                        seg.order = u32::from(order) + 1;
                        seg.coeff[0] = coeff(p.mmr_constant_int.get(i), p.mmr_constant.get(i))?;
                        for j in 0..seg.order as usize {
                            for k in 0..7 {
                                seg.coeff[1 + j * 7 + k] = coeff(
                                    p.mmr_coef_int.get(i).and_then(|a| a.get(j)?.get(k)),
                                    p.mmr_coef.get(i).and_then(|a| a.get(j)?.get(k)),
                                )?;
                            }
                        }
                    }
                    DoviMappingMethod::Invalid => bail!("无效的 RPU 重塑方法"),
                }
            }
        }
        Ok((transform, peak))
    }
}

fn with_matrices(bias: [f32; 3], nonlinear: [f32; 9], linear: [f32; 9]) -> DoviTransform {
    // LMS (with the RPU correction applied) to BT.2020, as in libplacebo.
    const LMS: [[f32; 3]; 3] = [
        [3.064_396_8, -2.165_961_3, 0.101_557_41],
        [-0.656_131_3, 1.785_569_4, -0.129_439_5],
        [0.017_360_633, -0.047_244_53, 1.029_889_5],
    ];
    DoviTransform {
        bias,
        nonlinear: *nonlinear.as_chunks::<3>().0.first_chunk().unwrap(),
        linear: LMS.map(|row| {
            std::array::from_fn(|col| (0..3).map(|k| row[k] * linear[k * 3 + col]).sum())
        }),
        ..Default::default()
    }
}

fn segments(curve: &mut DoviCurve, pivots: usize) -> Result<usize> {
    ensure!((2..=9).contains(&pivots), "无效的重塑分段数");
    curve.count = (pivots - 1) as u32;
    Ok(pivots - 1)
}

fn from_ffmpeg(metadata: &FfmpegDoviMetadata) -> Result<(DoviTransform, Option<f32>)> {
    let h = metadata.rpu_header().context("无 RPU 头")?;
    let mapping = metadata.data_mapping().context("无重塑参数")?;
    let c = metadata.color_metadata().context("无色彩参数")?;
    ensure!(
        h.bl_bit_depth == 10 && h.coef_log2_denom <= 32,
        "无效的 RPU 精度"
    );
    let mut result = with_matrices(
        c.ycc_to_rgb_offset.map(av_q2d),
        c.ycc_to_rgb_matrix.map(av_q2d),
        c.rgb_to_lms_matrix.map(av_q2d),
    );
    let scale = 2.0f32.powi(-i32::from(h.coef_log2_denom));
    for (out, src) in result.curves.iter_mut().zip(&mapping.curves) {
        let count = segments(out, src.num_pivots.into())?;
        out.pivots = src.pivots.map(|x| x as f32 / 1024.);
        for (i, seg) in out.pieces[..count].iter_mut().enumerate() {
            match src.mapping_idc[i] {
                0 => {
                    let n = src.poly_order[i] as usize;
                    ensure!((1..=2).contains(&n), "无效的多项式阶数");
                    for j in 0..=n {
                        seg.coeff[j] = src.poly_coef[i][j] as f32 * scale;
                    }
                }
                1 => {
                    seg.order = src.mmr_order[i].into();
                    ensure!((1..=3).contains(&seg.order), "无效的 MMR 阶数");
                    seg.coeff[0] = src.mmr_constant[i] as f32 * scale;
                    for j in 0..seg.order as usize {
                        for k in 0..7 {
                            seg.coeff[1 + j * 7 + k] = src.mmr_coef[i][j][k] as f32 * scale;
                        }
                    }
                }
                _ => bail!("不支持的 RPU 重塑方法"),
            }
        }
    }
    ensure!(result.valid(), "FFmpeg RPU 重塑参数无效");
    Ok((result, ff_peak(metadata)))
}

fn peak(max: u16) -> Option<f32> {
    (1..=4095)
        .contains(&max)
        .then(|| pq_nits(max as f32 / 4095.))
}

fn scene_peak(min: u16, max: u16, avg: u16) -> Option<f32> {
    if avg == 0 || avg < min || avg > max {
        None
    } else {
        peak(max).map(|v| v.max(203.))
    }
}

fn shot_peak(scene: Option<f32>, master: Option<u16>) -> Option<f32> {
    let display = master.and_then(peak).filter(|v| *v >= 203.);
    [scene, display].into_iter().flatten().reduce(f32::min)
}

fn ff_peak(metadata: &FfmpegDoviMetadata) -> Option<f32> {
    let scene = metadata
        .level1()
        .and_then(|l| scene_peak(l.min_pq, l.max_pq, l.avg_pq));
    shot_peak(scene, metadata.source_luminance_pq().map(|(_, max)| max))
}

fn raw_peak(rpu: &DoviRpu) -> Option<f32> {
    let dm = rpu.vdr_dm_data.as_ref()?;
    let scene = match dm.get_block(1) {
        Some(ExtMetadataBlock::Level1(l)) => scene_peak(l.min_pq, l.max_pq, l.avg_pq),
        _ => None,
    };
    shot_peak(scene, Some(dm.source_max_pq))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ffmpeg::AvFrame;
    use dolby_vision::rpu::generate::{GenerateConfig, GenerateProfile};

    #[test]
    fn raw_profile5_metadata_is_required_and_resolves_neutral_ipt() {
        let raw = DoviRpu::profile5_config(&GenerateConfig {
            profile: GenerateProfile::Profile5,
            ..Default::default()
        })
        .unwrap()
        .write_rpu()
        .unwrap();
        let raw = DoviFrameMetadata::from_rpu_payload(&raw).unwrap();
        let mut state = ColorState::default();
        let mut frame = AvFrame::new().unwrap();
        // SAFETY: the frame is owned for the duration of this test.
        let f = unsafe { &*frame.as_mut_ptr() };
        assert!(state.picture(f, true, None, None).is_err());
        let color = state.picture(f, false, Some(&raw), None).unwrap();
        let transform = color.dovi.unwrap();
        assert!(transform.valid());
        let neutral = transform.to_nits([0.5; 3]);
        for c in neutral {
            assert!((c - 92.25).abs() < 2., "{neutral:?}");
        }
        assert!(state.picture(f, false, None, None).unwrap().dovi.is_none());
    }

    #[test]
    fn signal_changes_and_unspecified_hdr_primaries() {
        use ffi::AVColorTransferCharacteristic::*;
        let mut state = ColorState::default();
        let mut frame = AvFrame::new().unwrap();
        // SAFETY: the frame is owned exclusively for this test.
        let f = unsafe { &mut *frame.as_mut_ptr() };
        for (trc, transfer, primaries) in [
            (AVCOL_TRC_SMPTE2084, Transfer::Pq, Primaries::Bt2020),
            (AVCOL_TRC_ARIB_STD_B67, Transfer::Hlg, Primaries::Bt2020),
            (AVCOL_TRC_BT709, Transfer::Sdr, Primaries::Bt709),
        ] {
            f.color_trc = trc;
            let color = state.picture(f, false, None, None).unwrap();
            assert_eq!((color.transfer, color.primaries), (transfer, primaries));
        }
    }

    #[test]
    fn compatible_profile8_preserves_the_base_layer_transfer() {
        use ffi::AVColorTransferCharacteristic::*;
        let mut state = ColorState::default();
        let mut frame = AvFrame::new().unwrap();
        let pq = DoviRpu::profile81_config(&GenerateConfig::default()).unwrap();
        let hlg = DoviRpu::profile84_config(&GenerateConfig {
            profile: GenerateProfile::Profile84,
            ..Default::default()
        })
        .unwrap();
        for (rpu, trc, expected) in [
            (pq, AVCOL_TRC_SMPTE2084, Transfer::Pq),
            (hlg, AVCOL_TRC_ARIB_STD_B67, Transfer::Hlg),
        ] {
            let raw = DoviFrameMetadata::from_rpu_payload(&rpu.write_rpu().unwrap()).unwrap();
            assert_eq!(raw.profile, 8);
            // SAFETY: the frame is owned exclusively for this test.
            let f = unsafe { &mut *frame.as_mut_ptr() };
            f.color_trc = trc;
            let color = state.picture(f, false, Some(&raw), None).unwrap();
            assert!(color.dovi.is_none());
            assert_eq!(color.transfer, expected);
        }
    }

    #[test]
    fn malformed_curves_and_peaks_do_not_reach_shader() {
        let mut curve = DoviCurve::default();
        assert!(segments(&mut curve, 1).is_err());
        assert!(segments(&mut curve, 10).is_err());
        assert_eq!(segments(&mut curve, 9).unwrap(), 8);
        assert_eq!(scene_peak(10, 3000, 1), None);
        assert_eq!(scene_peak(0, 4096, 100), None);
        assert_eq!(shot_peak(None, Some(0)), None);
        assert_eq!(shot_peak(Some(250.), Some(3200)), Some(250.));
        assert_eq!(shot_peak(Some(3000.), Some(3000)), peak(3000));
    }
}
