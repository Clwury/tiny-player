//! Exercise PlaybackPage over loopback HTTP without an Emby account.
//! Run once each with TINY_HWDEC=off and TINY_HWDEC=videotoolbox.
//! Set TINY_SMOKE_HDR=1 for a 10-bit PQ surface in the real window.
#[cfg(target_os = "macos")]
#[path = "../tests/support/macos.rs"]
mod fixture;

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This window smoke test requires macOS.");
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    smoke::run()
}

#[cfg(target_os = "macos")]
mod smoke {
    use std::{
        io::{self, BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::Arc,
        thread,
        time::Duration,
    };

    use anyhow::Result;
    use gpui::{AppContext, Bounds, WindowBounds, WindowOptions, px, size};
    use tiny_player::{emby::EmbyClient, player};

    fn respond(mut socket: TcpStream, bytes: &[u8]) -> io::Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut lines = BufReader::new(&socket).lines();
        let Some(request) = lines.next().transpose()? else {
            return Ok(());
        };
        if !request.starts_with("GET /video.mkv ") {
            return write!(
                socket,
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
            );
        }
        let len = bytes.len();
        let mut range = None;
        for line in lines {
            let line = line?.to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some((start, end)) = line
                .strip_prefix("range: bytes=")
                .and_then(|value| value.split_once('-'))
                && let Ok(start) = start.parse::<usize>()
            {
                range = Some((start, end.parse::<usize>().unwrap_or(len - 1).min(len - 1)));
            }
        }
        let body = if let Some((start, end)) = range {
            let Some(body) = bytes.get(start..=end).filter(|body| !body.is_empty()) else {
                return write!(
                    socket,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\n\r\n"
                );
            };
            write!(
                socket,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{len}\r\n"
            )?;
            body
        } else {
            write!(socket, "HTTP/1.1 200 OK\r\n")?;
            bytes
        };
        write!(
            socket,
            "Content-Type: video/x-matroska\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        socket.write_all(body)
    }

    fn local_request(hdr: bool) -> Result<player::PlaybackRequest> {
        let dir = tempfile::tempdir()?;
        let clip = dir.path().join("video.mkv");
        super::fixture::write_clip(&clip, hdr)?;
        let bytes = Arc::new(std::fs::read(clip)?);
        let len = bytes.len();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let bytes = bytes.clone();
                thread::spawn(move || {
                    let _ = respond(socket, &bytes);
                });
            }
        });
        Ok(player::PlaybackRequest {
            launch_timing: None,
            title: if hdr {
                "HDR local preview"
            } else {
                "SDR local preview"
            }
            .into(),
            url: format!("http://127.0.0.1:{port}/video.mkv"),
            http_headers: vec![],
            content_length: Some(len as u64),
            audio_tracks: vec![],
            subtitle_tracks: vec![],
            selected_tracks: player::PlaybackTrackSelection {
                audio_stream_index: Some(1),
                subtitle_stream_index: Some(3),
                ..Default::default()
            },
            track_preference_key: player::PlaybackTrackPreferenceKey {
                item_id: "test".into(),
                media_source_id: "src".into(),
            },
            remember_subtitle_on_start: false,
            initial_position_seconds: 0.,
            queue: player::PlaybackQueue::new(vec![], 0),
            emby: player::EmbyPlaybackContext {
                client: EmbyClient::new("smoke".into())?,
                server: serde_json::from_value(serde_json::json!({
                    "id":"local", "endpoint":{"protocol":"Http","address":"127.0.0.1","port":port,"path":"/emby"},
                    "username":"test","password":"","user_id":"test","access_token":"local-test","added_at_unix":0
                }))?,
                item_id: "test".into(),
                media_source_id: "src".into(),
                play_session_id: None,
                run_time_ticks: Some(80_000_000),
            },
        })
    }

    pub fn run() -> Result<()> {
        tracing_subscriber::fmt()
            .with_env_filter("warn,tiny_playback::video_presenter=debug,tiny_playback::backend::ffmpeg::codec=info")
            .init();
        let hdr = std::env::var("TINY_SMOKE_HDR").as_deref() == Ok("1");
        let request = local_request(hdr)?;
        tiny_player::run_with_windows(move |cx| {
            let bounds = Bounds::centered(None, size(px(820.), px(500.)), cx);
            let window = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |_, cx| cx.new(|cx| player::PlaybackPage::new(request, cx)),
            );
            cx.spawn(async move |cx| {
                let window = window.await.expect("open the playback window");
                let mut previous = None;
                for _ in 0..24 {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    // Read only in this test. Sample the video interior away from
                    // the controls so a fading overlay cannot fake playback.
                    let (image, signal) = window
                        .update(cx, |_, window, _| {
                            let signal = window
                                .rendered_scene()
                                .surfaces
                                .iter()
                                .find_map(|s| s.video_color.as_ref().map(|c| c.label()));
                            (window.render_to_image(), signal)
                        })
                        .expect("playback window closed");
                    let image = image.expect("render the GPUI scene");
                    let samples: Vec<_> = (1..10)
                        .flat_map(|y| (1..19).map(move |x| (x, y)))
                        .map(|(x, y)| {
                            *image.get_pixel(x * image.width() / 20, (y + 4) * image.height() / 18)
                        })
                        .collect();
                    let colored = samples
                        .iter()
                        .filter(|p| p[0].abs_diff(p[1]) > 60 || p[0].abs_diff(p[2]) > 60)
                        .count();
                    if colored > samples.len() / 3 {
                        if previous.as_ref().is_some_and(|last| last != &samples) {
                            let actual = signal.unwrap_or("SDR");
                            let expected = if hdr { "HDR10 / PQ" } else { "SDR" };
                            if actual != expected {
                                eprintln!("Expected {expected}, received {actual}");
                                std::process::exit(1);
                            }
                            eprintln!("PlaybackPage displayed changing {actual} frames over HTTP");
                            cx.update(|cx| cx.quit());
                            return;
                        }
                        previous = Some(samples);
                    }
                }
                eprintln!("No moving video received within 12 seconds");
                std::process::exit(1);
            })
            .detach();
        });
        Ok(())
    }
}
