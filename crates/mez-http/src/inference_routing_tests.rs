//! Physical exchange counts at the production inference/fetch transport boundary.
//! All listeners are owned loopback fixtures; no provider or configuration is used.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Read the whole small request so closing the fixture cannot reset an unread
/// POST body and accidentally make a redirect appear to have been refused.
async fn read_request(stream: &mut tokio::net::TcpStream) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0);
        bytes.extend_from_slice(&buffer[..read]);
        assert!(bytes.len() < 16 * 1024);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..end]).unwrap();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                return;
            }
        }
    }
}

/// Listen throughout the request and for a full real-time window after it
/// returns. A slow primary exchange cannot consume the observation window.
async fn observe_target(
    listener: tokio::net::TcpListener,
    completed: tokio::sync::oneshot::Receiver<()>,
) -> usize {
    let (mut socket, _) = tokio::select! {
        biased;
        accepted = listener.accept() => accepted.unwrap(),
        () = async {
            completed.await.unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
        } => return 0,
    };
    read_request(&mut socket).await;
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}").await.unwrap();
    1
}

async fn check_exchange(status: u16, inference: bool, stream: bool) {
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_url = format!("http://{}/target", target.local_addr().unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/source", listener.local_addr().unwrap());
    let source = async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket.write_all(format!(
            "HTTP/1.1 {status} Redirect\r\nLocation: {target_url}\r\nContent-Length: 2\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{}}"
        ).as_bytes()).await.unwrap();
    };
    let (completed, completion) = tokio::sync::oneshot::channel();
    let exchange = async move {
        let request = ProviderHttpRequest {
            method: "POST".into(),
            url,
            headers: BTreeMap::new(),
            body: "{}".into(),
            timeouts: ProviderHttpTimeouts::from_total(1_000),
            max_response_bytes: Some(4096),
        };
        let response = if !inference {
            let mut observer = |_| Box::pin(async {}) as Pin<Box<dyn Future<Output = ()> + Send>>;
            ReqwestProviderHttpTransport
                .send_async_with_body_chunks(&request, &mut observer)
                .await
                .unwrap()
                .response
        } else if stream {
            let mut observer = |_| Box::pin(async {}) as Pin<Box<dyn Future<Output = ()> + Send>>;
            ReqwestProviderHttpTransport
                .send_async_with_sse_events(&request, &mut observer)
                .await
                .unwrap()
        } else {
            ReqwestProviderHttpTransport
                .send_async(&request)
                .await
                .unwrap()
        };
        // The target may have already responded and dropped its receiver.
        let _ = completed.send(());
        response
    };
    let (_, response, physical_extra) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(source, exchange, observe_target(target, completion))
    })
    .await
    .unwrap_or_else(|_| {
        panic!("redirect fixture watchdog: status={status} inference={inference} stream={stream}")
    });
    assert_eq!(
        physical_extra,
        usize::from(!inference),
        "status={status} inference={inference} stream={stream}"
    );
    assert_eq!(response.status_code, if inference { status } else { 200 });
}

/// Each status uses isolated endpoints. Keep both orders of each ordinary
/// fetch/inference pair sequential to exercise the shared policy cache.
async fn check_redirect_status(status: u16) {
    for reverse in [false, true] {
        for stream in [false, true] {
            for inference in if reverse {
                [true, false]
            } else {
                [false, true]
            } {
                check_exchange(status, inference, stream).await;
            }
        }
    }
}

macro_rules! redirect_rows {
    ($($test:ident: $status:literal),+ $(,)?) => {$(
        #[tokio::test]
        async fn $test() {
            check_redirect_status($status).await;
        }
    )+};
}

redirect_rows! {
    inference_redirect_301_never_issues_hidden_exchanges: 301,
    inference_redirect_302_never_issues_hidden_exchanges: 302,
    inference_redirect_303_never_issues_hidden_exchanges: 303,
    inference_redirect_307_never_issues_hidden_exchanges: 307,
    inference_redirect_308_never_issues_hidden_exchanges: 308,
}

/// A live ordinary-fetch client must not lend its redirect policy to search.
#[tokio::test]
async fn search_keeps_fixed_destination_after_fetch_pool_warmup() {
    check_exchange(302, false, false).await;
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_url = format!("http://{}/target", target.local_addr().unwrap());
    let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = ProviderHttpRequest {
        method: "GET".into(),
        url: format!("http://{}/search", source.local_addr().unwrap()),
        headers: BTreeMap::new(),
        body: String::new(),
        timeouts: ProviderHttpTimeouts::from_total(1_000),
        max_response_bytes: Some(4096),
    };
    let (completed, completion) = tokio::sync::oneshot::channel();
    let serve = async {
        let (mut socket, _) = source.accept().await.unwrap();
        read_request(&mut socket).await;
        socket.write_all(format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ).as_bytes()).await.unwrap();
    };
    let search = async {
        let mut observer = |_| Box::pin(async {}) as Pin<Box<dyn Future<Output = ()> + Send>>;
        let response = ReqwestProviderHttpTransport
            .send_search_async_with_body_chunks(&request, &mut observer)
            .await;
        let _ = completed.send(());
        response.unwrap()
    };
    let (_, exchange, extra) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, search, observe_target(target, completion))
    })
    .await
    .expect("search redirect fixture watchdog");
    assert_eq!(exchange.response.status_code, 302);
    assert_eq!(extra, 0);
}

#[tokio::test]
async fn target_observation_counts_exchange_after_primary_completion() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (completed, completion) = tokio::sync::oneshot::channel();
    completed.send(()).unwrap();
    let extra = async {
        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        socket
            .write_all(b"GET /target HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    };
    let (count, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(observe_target(listener, completion), extra)
    })
    .await
    .expect("secondary exchange fixture watchdog");
    assert_eq!(count, 1, "a secondary exchange must not look like zero");
}
