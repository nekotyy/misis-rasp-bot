use std::io::{Read, Write};

use misis_rasp_core::notification::ApiTransport;

fn read_request(stream: &mut std::net::TcpStream) -> (String, Vec<u8>) {
    let mut buffer = vec![0u8; 65536];
    let size = stream.read(&mut buffer).unwrap();
    buffer.truncate(size);
    let header_end = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .unwrap_or(buffer.len());
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut body = buffer[header_end..].to_vec();
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    while body.len() < content_length {
        let mut chunk = vec![0u8; 65536];
        let read = stream.read(&mut chunk).unwrap();
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    (headers, body)
}

fn respond(stream: &mut std::net::TcpStream, body: &str) {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
    .unwrap();
}

#[tokio::test]
async fn telegram_document_is_uploaded_as_multipart() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (headers, body) = read_request(&mut stream);
        assert!(headers.contains("POST /botfake/sendDocument"));
        assert!(headers.to_ascii_lowercase().contains("multipart/form-data"));
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"document\""));
        assert!(text.contains("lesson_counters.json"));
        respond(&mut stream, r#"{"ok":true,"result":{"message_id":1}}"#);
    });
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lesson_counters.json");
    std::fs::write(&file, r#"{"groups":[]}"#).unwrap();
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "fake".into(), "5.131").unwrap();
    api.send_telegram_document(42, &file, "lesson_counters.json", "Выгрузка")
        .await
        .unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn vk_document_is_uploaded_and_sent() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let upload_url = format!("http://{addr}/upload");
    let server = std::thread::spawn(move || {
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, body) = read_request(&mut stream);
            let head = headers.to_ascii_lowercase();
            if head.contains("docs.getmessagesuploadserver") {
                respond(
                    &mut stream,
                    &format!(r#"{{"response":{{"upload_url":"{upload_url}"}}}}"#),
                );
            } else if head.contains("post /upload") {
                respond(&mut stream, r#"{"file":"saved"}"#);
            } else if head.contains("docs.save") {
                respond(&mut stream, r#"{"response":[{"owner_id":-1,"id":77}]}"#);
            } else if head.contains("messages.send") {
                let text = String::from_utf8_lossy(&body);
                assert!(text.contains("doc-1_77"), "{text}");
                respond(&mut stream, r#"{"response":1}"#);
            } else {
                respond(&mut stream, r#"{"error":{"error_code":1}}"#);
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bot.db");
    std::fs::write(&file, b"sqlite").unwrap();
    let base = format!("http://{addr}");
    let api = ApiTransport::new(&base, &base, "fake".into(), "fake".into(), "5.131").unwrap();
    api.send_vk_document(42, &file, "bot.db", "Выгрузка базы")
        .await
        .unwrap();
    server.join().unwrap();
}
