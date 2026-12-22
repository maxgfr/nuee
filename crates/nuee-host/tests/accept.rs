//! The gateway outlives a moment without file descriptors. Alone in its file: the limit it lowers
//! is the whole process's.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use nix::sys::resource::{Resource, getrlimit, setrlimit};
use nuee_host::gateway::{Gateway, GatewayConfig};

#[tokio::test(flavor = "multi_thread")]
async fn running_out_of_file_descriptors_does_not_stop_the_gateway() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listen");
    let addr = listener.local_addr().expect("addr");
    // Waits to be accepted when no descriptor is left. macOS drops it, Linux keeps it queued.
    let early = TcpStream::connect(addr).expect("connect");

    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE).expect("getrlimit");
    setrlimit(Resource::RLIMIT_NOFILE, 3, hard).expect("lower the limit");
    let gateway = Gateway::new(GatewayConfig { scripts: false }, None);
    let server = tokio::spawn(gateway.serve(listener));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let ended = server.is_finished();
    setrlimit(Resource::RLIMIT_NOFILE, soft, hard).expect("restore the limit");
    assert!(!ended, "the gateway stopped at the first failed accept");

    drop(early);

    let mut client = TcpStream::connect(addr).expect("connect again");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    client
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: g\r\nConnection: close\r\n\r\n")
        .expect("request");
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("answer");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    server.abort();
}
