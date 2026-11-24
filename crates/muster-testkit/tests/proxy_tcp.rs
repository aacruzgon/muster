//! The fault proxy against a plain TCP echo server: each control does what it says.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use muster_testkit::proxy::FaultProxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const SECOND: Duration = Duration::from_secs(5);

/// A TCP echo server: sends back what it reads. Returns its address and its task.
async fn echo_server() -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, task)
}

/// Writes `message` and reads back that many bytes, within `within`.
async fn round_trip(stream: &mut TcpStream, message: &[u8], within: Duration) -> Vec<u8> {
    stream.write_all(message).await.unwrap();
    let mut back = vec![0_u8; message.len()];
    tokio::time::timeout(within, stream.read_exact(&mut back))
        .await
        .expect("the echo arrived in time")
        .unwrap();
    back
}

/// Whether `stream` is closed from the other side: the read ends or errors, within `within`.
async fn is_closed(stream: &mut TcpStream, within: Duration) -> bool {
    let mut buf = [0_u8; 64];
    match tokio::time::timeout(within, stream.read(&mut buf)).await {
        Ok(Ok(0) | Err(_)) => true,
        Ok(Ok(_)) | Err(_) => false,
    }
}

/// Waits until `condition` holds, up to 5 seconds.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn proxied_echo() -> (FaultProxy, tokio::task::JoinHandle<()>) {
    let (upstream, task) = echo_server().await;
    (FaultProxy::start(upstream).await.unwrap(), task)
}

#[tokio::test]
async fn forwards_both_ways_and_counts_what_it_saw() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(round_trip(&mut client, b"hello", SECOND).await, b"hello");
    assert_eq!(proxy.connections(), 1);
    assert_eq!(proxy.bytes_from_client(), 5);
    assert_eq!(proxy.bytes_from_server(), 5);
    assert_eq!(proxy.cuts(), 0);
}

#[tokio::test]
async fn delay_slows_each_chunk_and_zero_removes_it() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut client, b"warm", SECOND).await;

    proxy.delay(Duration::from_millis(200));
    let started = Instant::now();
    round_trip(&mut client, b"slow", SECOND).await;
    // One delay on the way to the server and one on the way back.
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "took {:?}",
        started.elapsed()
    );

    proxy.delay(Duration::ZERO);
    let started = Instant::now();
    round_trip(&mut client, b"fast", SECOND).await;
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn drop_traffic_holds_everything_without_closing_and_forward_delivers_it() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut client, b"warm", SECOND).await;

    proxy.drop_traffic();
    client.write_all(b"held").await.unwrap();
    // The proxy read the bytes (the stimulus arrived), and nothing came back, though the
    // connection is open.
    eventually("the proxy to read the held bytes", || {
        proxy.bytes_from_client() == 8
    })
    .await;
    let mut buf = [0_u8; 4];
    let waited = tokio::time::timeout(Duration::from_millis(300), client.read(&mut buf)).await;
    assert!(
        waited.is_err(),
        "nothing may arrive while dropping, got {waited:?}"
    );
    assert_eq!(
        proxy.bytes_from_server(),
        4,
        "the echo never saw the held bytes"
    );

    proxy.forward();
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"held");
}

#[tokio::test]
async fn drop_traffic_also_holds_new_connections() {
    let (proxy, _echo) = proxied_echo().await;
    proxy.drop_traffic();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"late").await.unwrap();
    let mut buf = [0_u8; 4];
    assert!(
        tokio::time::timeout(Duration::from_millis(300), client.read(&mut buf))
            .await
            .is_err()
    );
    proxy.forward();
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"late");
}

#[tokio::test]
async fn cut_all_closes_every_open_connection_and_later_ones_work() {
    let (proxy, _echo) = proxied_echo().await;
    let mut a = TcpStream::connect(proxy.addr()).await.unwrap();
    let mut b = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut a, b"a", SECOND).await;
    round_trip(&mut b, b"b", SECOND).await;

    proxy.cut_all();
    assert!(
        is_closed(&mut a, SECOND).await,
        "the first connection is closed"
    );
    assert!(
        is_closed(&mut b, SECOND).await,
        "the second connection is closed"
    );
    eventually("both cuts to be counted", || proxy.cuts() == 2).await;

    let mut c = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(round_trip(&mut c, b"after", SECOND).await, b"after");
    assert_eq!(
        proxy.cuts(),
        2,
        "a connection made after the cut is not cut"
    );
}

/// A server that records what it receives and answers each read with `ok`.
async fn recording_server() -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        return;
                    }
                    record.lock().unwrap().extend_from_slice(&buf[..n]);
                    if stream.write_all(b"ok").await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn cut_next_after_n_bytes_sends_them_and_loses_the_answer() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    proxy.cut_next_after(6);
    assert!(proxy.cut_is_armed());

    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"0123456789").await.unwrap();

    // The connection is cut, the client never hears `ok`, and the server got the first six
    // bytes and nothing more.
    assert!(is_closed(&mut client, SECOND).await);
    eventually("the server to receive the bytes", || {
        seen.lock().unwrap().len() == 6
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(seen.lock().unwrap().as_slice(), b"012345");
    assert_eq!(proxy.cuts(), 1);
    assert!(!proxy.cut_is_armed(), "the cut was claimed");
    assert_eq!(
        proxy.bytes_from_server(),
        2,
        "the server's answer reached the proxy, not the client"
    );
}

#[tokio::test]
async fn cut_next_after_counts_across_writes() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    proxy.cut_next_after(6);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"abcd").await.unwrap();
    // The first write is forwarded whole, and answered, because fewer than 6 bytes were sent.
    let mut ok = [0_u8; 2];
    tokio::time::timeout(SECOND, client.read_exact(&mut ok))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ok, b"ok");
    client.write_all(b"efgh").await.unwrap();
    assert!(is_closed(&mut client, SECOND).await);
    eventually("the server to receive six bytes", || {
        seen.lock().unwrap().len() == 6
    })
    .await;
    assert_eq!(seen.lock().unwrap().as_slice(), b"abcdef");
}

#[tokio::test]
async fn cut_next_after_zero_forwards_nothing() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    proxy.cut_next_after(0);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(b"never").await.unwrap();
    assert!(is_closed(&mut client, SECOND).await);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(
        proxy.bytes_from_client(),
        5,
        "the proxy did read what the client sent"
    );
}

#[tokio::test]
async fn an_armed_cut_hits_a_connection_that_was_already_open_and_only_one() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut open = TcpStream::connect(proxy.addr()).await.unwrap();
    let mut bystander = TcpStream::connect(proxy.addr()).await.unwrap();
    // Both are open before arming.
    eventually("both connections", || proxy.connections() == 2).await;

    proxy.cut_next_after(3);
    open.write_all(b"xyz").await.unwrap();
    assert!(is_closed(&mut open, SECOND).await, "the sender was cut");
    eventually("the server to receive xyz", || {
        seen.lock().unwrap().len() == 3
    })
    .await;

    // The other connection claims nothing, since the cut fired once.
    bystander.write_all(b"fine").await.unwrap();
    let mut ok = [0_u8; 2];
    tokio::time::timeout(SECOND, bystander.read_exact(&mut ok))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ok, b"ok");
    assert_eq!(proxy.cuts(), 1);
}

#[tokio::test]
async fn dropping_the_handle_stops_the_proxy_and_closes_its_connections() {
    let (proxy, _echo) = proxied_echo().await;
    let addr = proxy.addr();
    let mut client = TcpStream::connect(addr).await.unwrap();
    round_trip(&mut client, b"x", SECOND).await;

    drop(proxy);
    assert!(
        is_closed(&mut client, SECOND).await,
        "the open connection was closed"
    );
    eventually("the port to be closed", || {
        std::net::TcpStream::connect(addr).is_err()
    })
    .await;
}

#[tokio::test]
async fn a_dead_upstream_closes_the_client() {
    let (upstream, echo) = echo_server().await;
    echo.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert!(is_closed(&mut client, SECOND).await);
}
