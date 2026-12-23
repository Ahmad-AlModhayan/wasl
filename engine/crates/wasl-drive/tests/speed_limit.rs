//! The download limit holds whole downloads and range reads. Against a mocked Drive over loopback,
//! in real time.

mod common;

use std::time::{Duration, Instant};

use common::{FakeTokens, MockDrive};
use wiremock::ResponseTemplate;

const RATE: u64 = 256 * 1024;

#[tokio::test]
async fn a_download_and_a_range_read_are_held() {
    let drive = MockDrive::start().await;
    let client = drive.client(std::sync::Arc::new(FakeTokens::default()));
    client.config().download_limiter.set_bytes_per_second(RATE);
    let body = vec![7u8; 1 << 20];
    let dir = tempfile::tempdir().unwrap();

    drive.enqueue(ResponseTemplate::new(200).set_body_bytes(body.clone()));
    let started = Instant::now();
    client
        .download(
            "me",
            "F",
            &dir.path().join("f"),
            Some(body.len() as u64),
            |_, _| {},
        )
        .await
        .unwrap();
    // 1 MB at 256 KB/s is 4 seconds.
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    drive.enqueue(ResponseTemplate::new(206).set_body_bytes(body.clone()));
    let mut into = vec![0u8; body.len()];
    let started = Instant::now();
    assert_eq!(
        body.len(),
        client.read_range("me", "F", 0, &mut into).await.unwrap()
    );
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
}
