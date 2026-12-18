//! Local HEVC fixtures with two silent audio tracks, text and a PGS bitmap.
use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};

// A single 32x8 white rectangle on a 640x360 canvas, cleared at 7 seconds.
// FFmpeg can mux PGS but does not provide a text-to-PGS encoder.
fn bitmap_subtitle() -> Vec<u8> {
    let mut stream = Vec::new();
    let mut segment = |pts: u32, kind: u8, payload: &[u8]| {
        stream.extend(b"PG");
        stream.extend(pts.to_be_bytes());
        stream.extend(0_u32.to_be_bytes());
        stream.push(kind);
        stream.extend((payload.len() as u16).to_be_bytes());
        stream.extend(payload);
    };
    let start = 90_000;
    segment(
        start,
        0x16,
        &[
            2, 128, 1, 104, 0x20, 0, 0, 0x80, 0, 0, 1, 0, 0, 0, 0, 1, 48, 1, 44,
        ],
    );
    segment(start, 0x17, &[1, 0, 1, 48, 1, 44, 0, 32, 0, 8]);
    segment(start, 0x14, &[0, 0, 1, 235, 128, 128, 255]);
    let mut object = vec![0, 0, 0, 0xc0, 0, 0, 44, 0, 32, 0, 8];
    for _ in 0..8 {
        object.extend([0, 0xa0, 1, 0, 0]);
    }
    segment(start, 0x15, &object);
    segment(start, 0x80, &[]);
    segment(7 * start, 0x16, &[2, 128, 1, 104, 0x20, 0, 1, 0, 0, 0, 0]);
    segment(7 * start, 0x80, &[]);
    stream
}

pub fn write_clip(path: &Path, hdr: bool) -> Result<()> {
    let subtitles = path.with_extension("srt");
    let bitmap = path.with_extension("sup");
    fs::write(&bitmap, bitmap_subtitle())?;
    fs::write(
        &subtitles,
        format!(
            "1\n00:00:00,000 --> 00:00:07,800\nTiny Player {}\n",
            if hdr { "HDR" } else { "SDR" }
        ),
    )?;
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24:duration=8",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=stereo:sample_rate=48000:d=8",
            "-i",
        ])
        .arg(subtitles)
        .args(["-f", "sup", "-i"])
        .arg(bitmap)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-map",
            "3:s",
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            if hdr { "yuv420p10le" } else { "yuv420p" },
            "-x265-params",
            if hdr {
                "log-level=error:pools=2:keyint=24:colorprim=9:transfer=16:colormatrix=9:max-cll=1000,400"
            } else {
                "log-level=error:pools=2:keyint=24:colorprim=1:transfer=1:colormatrix=1"
            },
            "-colorspace",
            if hdr { "bt2020nc" } else { "bt709" },
            "-color_primaries",
            if hdr { "bt2020" } else { "bt709" },
            "-color_trc",
            if hdr { "smpte2084" } else { "bt709" },
            "-c:a:0",
            "aac",
            "-c:a:1",
            "flac",
            "-c:s:0",
            "srt",
            "-c:s:1",
            "copy",
        ])
        .arg(path)
        .status()
        .context("launch ffmpeg to encode the HEVC test clip")?;
    ensure!(status.success(), "failed to create the HEVC test clip");
    Ok(())
}

/// Two uniform patches yield stable reference values in 10-bit HEVC.
/// The Profile 5 patch contains neutral IPT, plus a real UNSPEC62 RPU per AU.
#[allow(dead_code)]
pub fn hdr_clip(path: &std::path::Path, transfer: &str, p5: bool) -> anyhow::Result<()> {
    use dolby_vision::rpu::{
        dovi_rpu::DoviRpu,
        generate::{GenerateConfig, GenerateProfile},
    };
    // Label the source before encoding. Otherwise FFmpeg can rescale
    // full-range IPT from limited YUV even with lossless HEVC enabled.
    let bright = if p5 { 770 } else { 900 };
    let range = if p5 { "full" } else { "limited" };
    let input = format!(
        "nullsrc=s=320x180:r=12:d=2,format=yuv420p10le,\
         geq=lum='if(lt(X,W/2),400,{bright})':cb=512:cr=512,\
         setparams=range={range}:color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc"
    );
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        &input,
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        &format!("log-level=error:pools=2:keyint=12:bframes=0:aud=1:lossless=1:max-cll=1200,400:colorprim=9:transfer={}:colormatrix=9:range={range}", if transfer == "smpte2084" { 16 } else { 18 }),
        "-color_primaries",
        "bt2020",
        "-colorspace",
        "bt2020nc",
        "-color_trc",
        transfer,
        "-color_range",
        if p5 { "pc" } else { "tv" },
    ]);
    if !p5 {
        anyhow::ensure!(cmd.arg(path).status()?.success(), "encode HDR clip");
        return Ok(());
    }
    let output = cmd.args(["-f", "hevc", "pipe:1"]).output()?;
    anyhow::ensure!(output.status.success(), "encode P5 base layer");
    let rpu = DoviRpu::profile5_config(&GenerateConfig {
        profile: GenerateProfile::Profile5,
        length: 24,
        ..Default::default()
    })?
    .write_hevc_unspec62_nalu()?;
    let mut raw = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (i, w) in output.stdout.windows(6).enumerate() {
        if w == [0, 0, 0, 1, 70, 1] && i > 0 {
            raw.extend_from_slice(&output.stdout[start..i]);
            raw.extend_from_slice(&[0, 0, 0, 1]);
            raw.extend_from_slice(&rpu);
            count += 1;
            start = i;
        }
    }
    anyhow::ensure!(count == 23, "{count} access unit delimiters");
    raw.extend_from_slice(&output.stdout[start..]);
    raw.extend_from_slice(&[0, 0, 0, 1]);
    raw.extend_from_slice(&rpu);
    let elementary = path.with_extension("hevc");
    std::fs::write(&elementary, raw)?;
    anyhow::ensure!(
        std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-r", "12", "-i"])
            .arg(&elementary)
            .args(["-c", "copy", "-strict", "unofficial"])
            .arg(path)
            .status()?
            .success(),
        "mux P5"
    );
    Ok(())
}
