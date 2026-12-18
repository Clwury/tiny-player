//! Local SDR fixture with two silent audio tracks, text and a PGS bitmap.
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

pub fn write_clip(path: &Path) -> Result<()> {
    let subtitles = path.with_extension("srt");
    let bitmap = path.with_extension("sup");
    fs::write(&bitmap, bitmap_subtitle())?;
    fs::write(
        &subtitles,
        "1\n00:00:00,000 --> 00:00:07,800\nTiny Player SDR\n",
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
            "-x265-params",
            "log-level=error:pools=2:keyint=24",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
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
        .context("launch ffmpeg to encode the SDR test clip")?;
    ensure!(status.success(), "failed to create the HEVC SDR test clip");
    Ok(())
}
