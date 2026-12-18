//! Per-picture signal metadata shared by the decoder, CPU fallback and Metal.
//! The C layouts below are emitted into the Metal header by cbindgen.
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Transfer {
    #[default]
    Sdr,
    Pq,
    Hlg,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Primaries {
    #[default]
    Bt709,
    Bt2020,
    DisplayP3,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoColor {
    pub transfer: Transfer,
    pub primaries: Primaries,
    /// Luma coefficients Kr and Kb of the Y'CbCr matrix.
    pub kr_kb: [f32; 2],
    /// Chroma sample phase in luma pixels relative to centered 4:2:0.
    pub chroma_offset: [f32; 2],
    pub peak_nits: f32,
    /// Active picture within a possibly padded decoder allocation.
    pub visible: [u32; 2],
    pub dovi: Option<Arc<DoviTransform>>,
}

impl Default for VideoColor {
    fn default() -> Self {
        Self {
            transfer: Transfer::Sdr,
            primaries: Primaries::Bt709,
            kr_kb: [0.299, 0.114],
            chroma_offset: [0.; 2],
            peak_nits: 1000.,
            visible: [0; 2],
            dovi: None,
        }
    }
}

impl VideoColor {
    pub fn hdr(&self) -> bool {
        self.transfer != Transfer::Sdr || self.dovi.is_some()
    }

    pub fn label(&self) -> &'static str {
        match self.transfer {
            _ if self.dovi.is_some() => "Dolby Vision P5",
            Transfer::Hlg => "HLG",
            Transfer::Pq => "HDR10 / PQ",
            Transfer::Sdr => "SDR",
        }
    }

    /// Account for the high-bit packing of P010 in a normalized R16 texture.
    pub fn uniforms(
        &self,
        ten_bit: bool,
        full: bool,
        size: [usize; 2],
        headroom: f32,
    ) -> VideoUniforms {
        let (unit, max_code, texture_scale) = if ten_bit {
            (4., 1023., 65535. / 64.)
        } else {
            (1., 255., 255.)
        };
        let (black, luma_span, chroma_span) = if full {
            (0., max_code, max_code)
        } else {
            (16. * unit, 219. * unit, 224. * unit)
        };
        let [kr, kb] = self.kr_kb;
        let kg = 1. - kr - kb;
        let (r, b) = (2. * (1. - kr), 2. * (1. - kb));
        let visible = std::array::from_fn(|i| {
            if self.visible[i] == 0 {
                1.
            } else {
                (self.visible[i] as f32 / size[i] as f32).min(1.)
            }
        });
        VideoUniforms {
            visible,
            chroma: std::array::from_fn(|i| self.chroma_offset[i] / size[i] as f32),
            range: [
                texture_scale / luma_span,
                -black / luma_span,
                texture_scale / chroma_span,
                -128. * unit / chroma_span,
            ],
            yuv: [r, -kb * b / kg, -kr * r / kg, b],
            gamut: match self.primaries {
                Primaries::Bt709 => [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
                Primaries::Bt2020 => [
                    [1.66049, -0.58764, -0.07285],
                    [-0.12455, 1.13290, -0.00835],
                    [-0.01815, -0.10058, 1.11873],
                ],
                Primaries::DisplayP3 => [
                    [1.22494, -0.22494, 0.],
                    [-0.04206, 1.04206, 0.],
                    [-0.01964, -0.07864, 1.09828],
                ],
            },
            transfer: match self.transfer {
                _ if self.dovi.is_some() => 3,
                Transfer::Sdr => 0,
                Transfer::Pq => 1,
                Transfer::Hlg => 2,
            },
            wide_sdr: u32::from(self.primaries != Primaries::Bt709),
            signal_scale: texture_scale / (max_code + 1.),
            peak: self.peak_nits.clamp(203., 10000.) / 203.,
            headroom: headroom.clamp(1., 10000. / 203.),
        }
    }
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct VideoUniforms {
    pub visible: [f32; 2],
    pub chroma: [f32; 2],
    pub range: [f32; 4],
    pub yuv: [f32; 4],
    pub gamut: [[f32; 3]; 3],
    pub transfer: u32,
    pub wide_sdr: u32,
    pub signal_scale: f32,
    pub peak: f32,
    pub headroom: f32,
}

/// Polynomial coefficients or MMR constant and up to three sets of seven terms.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct DoviSegment {
    pub order: u32,
    pub coeff: [f32; 22],
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct DoviCurve {
    pub count: u32,
    pub pivots: [f32; 9],
    pub pieces: [DoviSegment; 8],
}

#[repr(C)]
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DoviTransform {
    pub curves: [DoviCurve; 3],
    pub bias: [f32; 3],
    pub nonlinear: [[f32; 3]; 3],
    pub linear: [[f32; 3]; 3],
}

const _: () = assert!(size_of::<DoviTransform>() < 4096);

fn mul(matrix: [[f32; 3]; 3], x: [f32; 3]) -> [f32; 3] {
    matrix.map(|m| m[0] * x[0] + m[1] * x[1] + m[2] * x[2])
}

impl DoviTransform {
    pub fn valid(&self) -> bool {
        let plausible = |v: &f32| v.is_finite() && v.abs() < 1.0e6;
        self.bias.iter().all(plausible)
            && [&self.nonlinear, &self.linear].into_iter().all(|matrix| {
                matrix
                    .iter()
                    .all(|row| row.iter().all(plausible) && row.iter().any(|v| *v != 0.))
            })
            && self.curves.iter().all(|curve| {
                let n = curve.count as usize;
                (1..=8).contains(&n)
                    && curve.pivots[..=n].iter().all(|v| (0.0..=1.0).contains(v))
                    && curve.pivots[..=n].windows(2).all(|w| w[0] < w[1])
                    && curve.pieces[..n]
                        .iter()
                        .all(|p| p.order <= 3 && p.coeff.iter().all(plausible))
            })
    }

    /// Input codes divided by 2^bit_depth. The linear matrix already includes
    /// the LMS to BT.2020 transform, following the RPU color correction.
    pub fn to_nits(&self, samples: [f32; 3]) -> [f32; 3] {
        let sig: [f32; 3] = std::array::from_fn(|i| {
            let c = &self.curves[i];
            samples[i].clamp(c.pivots[0], c.pivots[c.count as usize])
        });
        let ipt = std::array::from_fn(|i| {
            let c = &self.curves[i];
            let x = sig[i];
            let index = c.pivots[1..c.count as usize].partition_point(|&p| x >= p);
            let p = &c.pieces[index];
            let value = if p.order == 0 {
                (p.coeff[2] * x + p.coeff[1]) * x + p.coeff[0]
            } else {
                let [a, b, c] = sig;
                let terms = [a, b, c, a * b, a * c, b * c, a * b * c];
                let mut power = terms;
                let mut value = p.coeff[0];
                for n in 0..p.order as usize {
                    for j in 0..7 {
                        value += power[j] * p.coeff[1 + n * 7 + j];
                        power[j] *= terms[j];
                    }
                }
                value
            };
            value.clamp(0., 1.) - self.bias[i]
        });
        mul(self.linear, mul(self.nonlinear, ipt).map(pq_nits))
    }
}

pub fn pq_nits(signal: f32) -> f32 {
    let p = signal.clamp(0., 1.).powf(32. / 2523.);
    10000. * ((p - 3424. / 4096.).max(0.) / (2413. / 128. - 2392. / 128. * p)).powf(16384. / 2610.)
}

fn hlg_scene(x: f32) -> f32 {
    if x <= 0.5 {
        x * x / 3.
    } else {
        (((x - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.
    }
}

fn encode(x: f32) -> f32 {
    if x <= 0.0031308 {
        12.92 * x
    } else {
        1.055 * x.powf(1. / 2.4) - 0.055
    }
}

impl VideoUniforms {
    /// CPU reference and headless fallback for the Metal fragment program.
    /// Input is the normalized texture value, including P010 padding.
    pub fn rgb(&self, yuv: [f32; 3], dovi: Option<&DoviTransform>) -> [f32; 3] {
        let linear = if let Some(transform) = dovi {
            transform
                .to_nits(yuv.map(|v| v * self.signal_scale))
                .map(|v| v / 203.)
        } else {
            let [ys, yb, cs, cb] = self.range;
            let [y, u, v] = [yuv[0] * ys + yb, yuv[1] * cs + cb, yuv[2] * cs + cb];
            let [r, gu, gv, b] = self.yuv;
            let rgb = [y + r * v, y + gu * u + gv * v, y + b * u].map(|v| v.clamp(0., 1.));
            match self.transfer {
                1 => rgb.map(|v| pq_nits(v) / 203.),
                2 => {
                    let scene = rgb.map(hlg_scene);
                    let luma = scene[0] * 0.2627 + scene[1] * 0.678 + scene[2] * 0.0593;
                    let gain = 1000. / 203. * luma.powf(0.2);
                    scene.map(|v| v * gain)
                }
                _ if self.wide_sdr != 0 => rgb.map(|v| v.powf(2.4)),
                _ => return rgb,
            }
        };
        let rgb = mul(self.gamut, linear).map(|x| x.max(0.));
        let x = rgb.into_iter().fold(0.0_f32, f32::max);
        let limit = if self.transfer == 0 {
            1.
        } else {
            self.headroom
        };
        let knee = 0.75 * limit;
        let mut out = x.min(limit);
        if self.peak > limit && x > knee {
            // Unit slope at the knee, reaching the display ceiling at source peak.
            let span = limit - knee;
            let delta = (x - knee).min(self.peak - knee);
            out = knee + delta / (1. + delta * (1. / span - 1. / (self.peak - knee)));
        }
        let scale = out / x.max(1.0e-7);
        rgb.map(|v| encode(v * scale))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_pq_levels_and_hlg_white() {
        assert!(pq_nits(0.) < 0.001);
        assert!((pq_nits(0.508_078_4) - 100.).abs() < 0.02);
        assert!((pq_nits(0.751_827) - 1000.).abs() < 0.2);
        assert!((pq_nits(1.) - 10000.).abs() < 1.);
        let u = VideoColor {
            transfer: Transfer::Hlg,
            ..Default::default()
        }
        .uniforms(true, false, [16, 16], 4.);
        let signal = |code| [code, 512., 512.].map(|v| v * 64. / 65535.);
        assert!((u.rgb(signal(721.), None)[0] - 1.).abs() < 0.005);
        assert!(u.rgb(signal(940.), None)[0] > 1.7);
    }

    #[test]
    fn limited_and_full_range_preserve_endpoints() {
        for (ten, full, black, white, neutral, unit) in [
            (false, false, 16., 235., 128., 1. / 255.),
            (false, true, 0., 255., 128., 1. / 255.),
            (true, false, 64., 940., 512., 64. / 65535.),
            (true, true, 0., 1023., 512., 64. / 65535.),
        ] {
            let u = VideoColor::default().uniforms(ten, full, [100, 100], 1.);
            for (code, expected) in [(black, 0.), (white, 1.)] {
                assert!(
                    u.rgb([code, neutral, neutral].map(|v| v * unit), None)
                        .iter()
                        .all(|v| (v - expected).abs() < 1e-5)
                );
            }
        }
    }
}
