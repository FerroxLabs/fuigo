//! Hash-checked downloads must see the bytes the server sent: no transparent decompression.

use std::time::Duration;

use fuigo_extra_ca::public_download::{BlockingPublicDownloadClient, PublicDownloadClient};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// gzip("hello"), served as an asset that happens to carry `Content-Encoding: gzip`.
const GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07,
    0x00, 0x86, 0xa6, 0x10, 0x36, 0x05, 0x00, 0x00, 0x00,
];

async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    GZ.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(GZ).await;
            });
        }
    });
    format!("http://{addr}/asset.tar.gz")
}

#[tokio::test]
async fn async_download_returns_the_bytes_as_sent() {
    let url = serve().await;
    let client = PublicDownloadClient::new(Duration::from_secs(5)).unwrap();
    let body = client.get(&url).await.unwrap().bytes().await.unwrap();
    assert_eq!(body.as_ref(), GZ);
}

#[tokio::test]
async fn blocking_download_returns_the_bytes_as_sent() {
    let url = serve().await;
    let body = tokio::task::spawn_blocking(move || {
        let client = BlockingPublicDownloadClient::new(Duration::from_secs(5)).unwrap();
        client.get(&url).unwrap().bytes().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(body.as_ref(), GZ);
}
