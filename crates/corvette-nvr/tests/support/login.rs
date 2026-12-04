// Login scaffolding shared by the login test binaries: raw exchange, response
// splitting, cookie handling, the login builder. Starts no server.

use std::collections::HashMap;
use std::path::Path;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const PASSWORD: &str = "correct horse battery staple";

async fn exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream.write_all(request).await.expect("request sent");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    response
}

fn http_parts(raw: &[u8]) -> (String, HashMap<String, String>, Vec<u8>) {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response has no header/body separator");
    let mut lines = std::str::from_utf8(&raw[..separator])
        .expect("head is ASCII")
        .split("\r\n");
    let status = lines.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    (status, headers, raw[separator + 4..].to_vec())
}

fn cookie_token(headers: &HashMap<String, String>) -> String {
    headers
        .get("set-cookie")
        .expect("Set-Cookie header")
        .split(';')
        .next()
        .expect("cookie list")
        .split_once('=')
        .expect("cookie name=value")
        .1
        .to_owned()
}

async fn login(socket: &Path, user: &str, password: &str) -> Vec<u8> {
    let body = format!(r#"{{"username":"{user}","password":"{password}"}}"#);
    let request = format!(
        "POST /corvette/api/v1/auth/login HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    exchange(socket, request.as_bytes()).await
}
