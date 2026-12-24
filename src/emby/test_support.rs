use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

use crate::server::{AddServerSubmission, Protocol, ServerEndpoint};

pub(crate) fn mock_server(
    responses: Vec<(u16, serde_json::Value)>,
) -> (AddServerSubmission, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = thread::spawn(move || {
        responses.into_iter().map(|(status, body)| {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let request = read_request(&mut stream);
            let body = body.to_string();
            write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            request
        }).collect()
    });
    (
        AddServerSubmission {
            endpoint: ServerEndpoint {
                protocol: Protocol::Http,
                address: "127.0.0.1".into(),
                port,
                path: String::new(),
            },
            username: "test-user".into(),
            password: "test-password".into(),
        },
        task,
    )
}

pub(crate) fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    loop {
        let mut buffer = [0; 4096];
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0);
        request.extend_from_slice(&buffer[..read]);
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..end]);
            let body_len = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + body_len {
                break;
            }
        }
    }
    String::from_utf8(request).unwrap()
}

pub(crate) fn auth_response(name: &str, token: &str) -> serde_json::Value {
    serde_json::json!({
        "AccessToken": token, "ServerId": "remote-server",
        "User": {"Id": "user-1", "ServerName": name}
    })
}

pub(crate) fn mock_sign_in(
    success: bool,
) -> (AddServerSubmission, thread::JoinHandle<Vec<String>>) {
    if !success {
        return mock_server(vec![(401, serde_json::json!({}))]);
    }
    // Views, Resume and Counts can arrive in any order.
    let mut responses = vec![(200, auth_response("UHD", "new-token"))];
    responses.extend(vec![
        (
            200,
            serde_json::json!({"Items":[], "TotalRecordCount":0})
        );
        3
    ]);
    mock_server(responses)
}
