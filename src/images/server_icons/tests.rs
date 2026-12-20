use super::*;
use crate::server::icon::TEST_ICONS;
use std::{io::Write, net::TcpListener, thread};

pub(crate) fn stub_icon() -> Arc<RenderImage> {
    decode_icon(include_bytes!("../../../assets/icons/emby.png")).unwrap()
}

pub(crate) fn mock_icon(status: u16, body: &[u8]) -> (String, thread::JoinHandle<String>) {
    mock_icon_responses(status, vec![body.to_owned()])
}

pub(crate) fn mock_icon_responses(
    status: u16,
    bodies: Vec<Vec<u8>>,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/icon.png", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let mut requests = String::new();
        for body in bodies {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                let mut buffer = [0; 1024];
                let read = stream.read(&mut buffer).unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
            requests.push_str(&String::from_utf8(request).unwrap());
        }
        requests
    });
    (url, task)
}

#[test]
fn catalog_requests_preserve_query_parameters_and_revalidate_without_emby_credentials() {
    let (url, request) = mock_icon(
        200,
        br#"{"icons":[{"name":"A","url":"https://example.com/a.png"}]}"#,
    );
    let icons = load_catalog(&format!("{url}?v=2&lang=zh")).unwrap();
    assert_eq!(icons[0].name, "A");
    let request = request.join().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /icon.png?v=2&lang=zh http/1.1\r\n"));
    assert!(request.contains("cache-control: no-cache, no-store"));
    assert!(!request.contains("authorization"));
    assert!(!request.contains("x-emby-token"));
}

#[test]
fn invalid_links_bad_responses_and_oversized_catalogs_are_rejected() {
    for url in [
        "",
        "not a URL",
        "file:///tmp/icons.json",
        "https://example:secret@example.com",
    ] {
        assert!(load_catalog(url).is_err());
    }
    for (status, body, expected) in [
        (503, b"unavailable".to_vec(), "无法下载图标库"),
        (200, b"html".to_vec(), "图标库格式无效"),
        (
            200,
            vec![0; MAX_CATALOG_BYTES as usize + 1],
            "图标库文件过大",
        ),
    ] {
        let (url, request) = mock_icon(status, &body);
        let error = load_catalog(&url).unwrap_err().to_string();
        assert!(error.starts_with(expected), "{error}");
        request.join().unwrap();
    }
}

#[test]
fn downloads_public_icons_without_emby_credentials_and_limits_render_size() {
    let (url, request) = mock_icon(200, include_bytes!("../../../assets/icons/tiny-player.png"));
    let icon = load_icon(&url).unwrap();
    assert_eq!(icon.size(0).width.0, 96);
    assert_eq!(icon.size(0).height.0, 96);
    let request = request.join().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /icon.png http/1.1\r\n"));
    assert!(!request.contains("authorization"));
    assert!(!request.contains("x-emby-token"));
    assert!(request.contains("cache-control: no-cache, no-store"));
}

#[test]
fn cached_card_icons_load_again_after_the_server_is_offline() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = include_bytes!("../../../assets/icons/tiny-player.png");
    let (url, request) = mock_icon(200, bytes);
    load_cached_icon_in(&url, directory.path()).unwrap();
    request.join().unwrap();
    assert_eq!(
        fs::read(icon_cache_path(&url, directory.path())).unwrap(),
        bytes
    );
    assert!(load_cached_icon_in(&url, directory.path()).is_ok());
}

#[test]
fn previews_fetch_the_url_even_when_a_card_icon_is_cached() {
    let directory = tempfile::tempdir().unwrap();
    let cached = include_bytes!("../../../assets/icons/tiny-player.png");
    let (url, request) = mock_icon(404, b"preview must reach the network");
    let path = icon_cache_path(&url, directory.path());
    fs::write(&path, cached).unwrap();
    assert!(load_cached_icon_in(&url, directory.path()).is_ok());
    assert!(load_icon(&url).is_err());
    request.join().unwrap();
    assert_eq!(fs::read(path).unwrap(), cached);
}

#[test]
fn reselecting_a_url_publishes_the_displayed_preview_and_discards_cancelled_writes() {
    let directory = tempfile::tempdir().unwrap();
    let cached = include_bytes!("../../../assets/icons/emby.png");
    let (url, request) = mock_icon(200, include_bytes!("../../../assets/icons/tiny-player.png"));
    let path = icon_cache_path(&url, directory.path());
    fs::write(&path, cached).unwrap();
    let preview = load_icon(&url).unwrap();
    request.join().unwrap();
    let late_card = PendingIcon::write(&url, directory.path(), cached).unwrap();
    let cancelled = PendingIcon::from_preview_in(&url, &stub_icon(), directory.path()).unwrap();
    let chosen = PendingIcon::from_preview_in(&url, &preview, directory.path()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), cached);
    chosen.commit().unwrap();
    let card = late_card.commit_if_missing(stub_icon()).unwrap();
    assert_eq!(preview.as_bytes(0), card.as_bytes(0));
    drop(cancelled);
    let offline = load_cached_icon_in(&url, directory.path()).unwrap();
    assert_eq!(preview.as_bytes(0), offline.as_bytes(0));
    assert_ne!(preview.as_bytes(0), stub_icon().as_bytes(0));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn corrupt_icon_cache_is_replaced_with_a_valid_download() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = include_bytes!("../../../assets/icons/tiny-player.png");
    let (url, request) = mock_icon(200, bytes);
    let path = icon_cache_path(&url, directory.path());
    fs::write(&path, b"incomplete image").unwrap();
    load_cached_icon_in(&url, directory.path()).unwrap();
    request.join().unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert!(load_cached_icon_in(&url, directory.path()).is_ok());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn failed_invalid_and_oversized_downloads_do_not_populate_the_icon_cache() {
    for (status, body) in [
        (404, b"not found".to_vec()),
        (200, b"not an image".to_vec()),
        (200, vec![0; MAX_ICON_BYTES as usize + 1]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (url, request) = mock_icon(status, &body);
        assert!(load_cached_icon_in(&url, directory.path()).is_err());
        request.join().unwrap();
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}

#[test]
fn every_catalog_url_has_a_distinct_bounded_cache_path() {
    let paths: std::collections::HashSet<_> = TEST_ICONS
        .iter()
        .map(|icon| icon_cache_path(&icon.url, Path::new("cache")))
        .collect();
    assert_eq!(paths.len(), TEST_ICONS.len());
    assert!(
        paths
            .iter()
            .all(|path| path.file_name().unwrap().len() == 20)
    );
    assert_ne!(
        icon_cache_path("https://one.example/icon.png?rev=1", Path::new("cache")),
        icon_cache_path("https://one.example/icon.png?rev=2", Path::new("cache")),
    );
}

#[test]
fn failed_responses_and_invalid_image_data_are_rejected() {
    for (status, body) in [
        (404, b"not found".as_slice()),
        (200, b"not an image".as_slice()),
    ] {
        let (url, request) = mock_icon(status, body);
        assert!(load_icon(&url).is_err());
        request.join().unwrap();
    }
}
