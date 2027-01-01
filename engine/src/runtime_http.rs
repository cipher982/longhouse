//! The HTTP client for requests to the Runtime Host, which carry this machine's device token.

/// Never follows a redirect. `X-Agents-Token` is a custom header, and reqwest strips only
/// `Authorization` and `Cookie` when a redirect leaves the host, so following one would hand the
/// token (and, on a 307, the transcript in the body) to wherever it points, plain http included.
/// The address checks in `plaintext_http` judge only the configured URL.
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
}

/// The same client with no other settings.
pub fn client() -> reqwest::Client {
    client_builder()
        .build()
        .expect("a client with only a redirect policy builds")
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    #[tokio::test]
    async fn the_device_token_does_not_follow_a_redirect() {
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let target = elsewhere.local_addr().unwrap();
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = host.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = host.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let reply = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n"
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let response = super::client()
            .post(format!("http://{address}/api/agents/runtime/events/batch"))
            .header("X-Agents-Token", "zdt_secret")
            .body("transcript")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 307);
        assert!(
            elsewhere.accept().is_err(),
            "the redirect target was contacted"
        );
    }
}
