//! The fault proxy against a plain TCP echo server: each control does what it says.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use muster_testkit::proxy::{FaultProxy, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// How long a test waits for what comes at once when the proxy is right: the end of a hang, and
/// no measure of how soon it came.
const HANG: Duration = Duration::from_secs(60);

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

/// Waits until `condition` holds, for [`HANG`] at most.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < HANG, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn proxied_echo() -> (FaultProxy, tokio::task::JoinHandle<()>) {
    let (upstream, task) = echo_server().await;
    (FaultProxy::start(upstream).await.unwrap(), task)
}

#[tokio::test]
async fn forwards_both_ways_and_counts_what_it_saw() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(round_trip(&mut client, b"hello", HANG).await, b"hello");
    assert_eq!(proxy.connections(), 1);
    assert_eq!(proxy.bytes_from_client(), 5);
    assert_eq!(proxy.bytes_from_server(), 5);
    assert_eq!(proxy.cuts(), 0);
}

#[tokio::test]
async fn delay_slows_each_chunk_and_zero_removes_it() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut client, b"warm", HANG).await;

    proxy.delay(Duration::from_millis(200));
    let started = Instant::now();
    round_trip(&mut client, b"slow", HANG).await;
    // One delay on the way to the server and one on the way back.
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "took {:?}",
        started.elapsed()
    );

    // A delay that the round trip couldn't come through in time, removed before it starts.
    proxy.delay(HANG * 10);
    proxy.delay(Duration::ZERO);
    round_trip(&mut client, b"fast", HANG).await;
}

/// Removing the delay lets go what already waits in it, not only what comes after: a chunk left
/// to wait it out would hold up everything behind it.
#[tokio::test]
async fn removing_the_delay_delivers_what_already_waits_in_it() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut client, b"warm", HANG).await;

    proxy.delay(HANG * 10);
    client.write_all(b"held").await.unwrap();
    eventually("the proxy to read the held bytes", || {
        proxy.bytes_from_client() == 8
    })
    .await;
    let mut buf = [0_u8; 4];
    let waited = tokio::time::timeout(Duration::from_millis(300), client.read(&mut buf)).await;
    assert!(waited.is_err(), "the bytes wait, got {waited:?}");

    proxy.delay(Duration::ZERO);
    tokio::time::timeout(HANG, client.read_exact(&mut buf))
        .await
        .expect("the held bytes came once the delay was removed")
        .unwrap();
    assert_eq!(&buf, b"held");
}

#[tokio::test]
async fn drop_traffic_holds_everything_without_closing_and_forward_delivers_it() {
    let (proxy, _echo) = proxied_echo().await;
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    round_trip(&mut client, b"warm", HANG).await;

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
    eventually("the proxy to read the held bytes", || {
        proxy.bytes_from_client() == 4
    })
    .await;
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
    round_trip(&mut a, b"a", HANG).await;
    round_trip(&mut b, b"b", HANG).await;

    proxy.cut_all();
    assert!(
        is_closed(&mut a, HANG).await,
        "the first connection is closed"
    );
    assert!(
        is_closed(&mut b, HANG).await,
        "the second connection is closed"
    );
    eventually("both cuts to be counted", || proxy.cuts() == 2).await;

    let mut c = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(round_trip(&mut c, b"after", HANG).await, b"after");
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
    assert!(is_closed(&mut client, HANG).await);
    eventually("the server to receive the bytes", || {
        seen.lock().unwrap().len() >= 6
    })
    .await;
    eventually("the server's answer to reach the proxy", || {
        proxy.bytes_from_server() >= 2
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

/// A cut keeps the server's side open for the grace that was set, and then closes it: the server
/// reads its end, and can send nothing more.
#[tokio::test]
async fn planted_1_never_closes_the_servers_side() {
    muster_testkit::proxy::PLANT.store(1, std::sync::atomic::Ordering::SeqCst);
    grace_ends().await;
}

#[tokio::test]
async fn planted_2_drains_without_end() {
    muster_testkit::proxy::PLANT.store(2, std::sync::atomic::Ordering::SeqCst);
    grace_ends().await;
}

#[tokio::test]
async fn planted_3_ignores_the_set_grace() {
    muster_testkit::proxy::PLANT.store(3, std::sync::atomic::Ordering::SeqCst);
    grace_ends().await;
}

#[tokio::test]
async fn a_cut_closes_the_servers_side_once_its_grace_is_over() {
    grace_ends().await;
}

async fn grace_ends() {
    // Longer than the usual 300 ms, so that a set grace that is ignored shows.
    const GRACE: Duration = Duration::from_millis(700);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = FaultProxy::start(listener.local_addr().unwrap())
        .await
        .unwrap();
    proxy.cut_grace(GRACE);
    proxy.cut_next_after(3);
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    let (mut server, _) = listener.accept().await.unwrap();

    let sent = Instant::now();
    client.write_all(b"abc").await.unwrap();
    assert!(is_closed(&mut client, HANG).await);
    let got = until_closed(&mut server, HANG)
        .await
        .expect("the grace ends");
    assert!(sent.elapsed() >= GRACE, "closed after {:?}", sent.elapsed());
    assert_eq!(got, b"abc");
    assert_eq!(proxy.cuts(), 1);

    // The proxy closed the whole connection, not only its sending side, which would read the same
    // here: what the server sends now is refused.
    let refused = async {
        while server.write_all(b"x").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(HANG, refused)
        .await
        .expect("the proxy reads no more");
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
    tokio::time::timeout(HANG, client.read_exact(&mut ok))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ok, b"ok");
    client.write_all(b"efgh").await.unwrap();
    assert!(is_closed(&mut client, HANG).await);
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
    assert!(is_closed(&mut client, HANG).await);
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
    assert!(is_closed(&mut open, HANG).await, "the sender was cut");
    eventually("the server to receive xyz", || {
        seen.lock().unwrap().len() == 3
    })
    .await;

    // The other connection claims nothing, since the cut fired once.
    bystander.write_all(b"fine").await.unwrap();
    let mut ok = [0_u8; 2];
    tokio::time::timeout(HANG, bystander.read_exact(&mut ok))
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
    round_trip(&mut client, b"x", HANG).await;

    drop(proxy);
    assert!(
        is_closed(&mut client, HANG).await,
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
    let _ = tokio::time::timeout(HANG, echo)
        .await
        .expect("the echo server stopped in time");
    eventually("the upstream port to be closed", || {
        std::net::TcpStream::connect(upstream).is_err()
    })
    .await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert!(is_closed(&mut client, HANG).await);
}

/// Writes `message` to a [`recording_server`] through the proxy and reads its `ok`.
async fn ask(stream: &mut TcpStream, message: &[u8]) -> Vec<u8> {
    stream.write_all(message).await.unwrap();
    let mut back = vec![0_u8; 2];
    tokio::time::timeout(HANG, stream.read_exact(&mut back))
        .await
        .expect("the answer arrived in time")
        .unwrap();
    back
}

/// What `stream` receives until it closes, within `within`: `None` if it never closed.
async fn until_closed(stream: &mut TcpStream, within: Duration) -> Option<Vec<u8>> {
    let mut got = Vec::new();
    let read = tokio::time::timeout(within, stream.read_to_end(&mut got)).await;
    match read {
        Ok(_) => Some(got),
        Err(_) => None,
    }
}

#[tokio::test]
async fn a_byte_cut_is_never_beaten_by_a_quick_answer() {
    // The server answers each read at once; the cut is marked before the last bytes go, so
    // the answer to them never arrives first, run after run.
    let (upstream, _seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    for run in 0..300 {
        proxy.cut_next_after(4);
        let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let got = until_closed(&mut client, HANG).await;
        assert_eq!(got.as_deref(), Some(&b""[..]), "run {run}");
    }
    assert_eq!(proxy.cuts(), 300);
}

#[tokio::test]
async fn lose_answer_cuts_when_the_answer_comes_and_forwards_none_of_it() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    // A request before the arming, and one after that doesn't match, are answered.
    assert_eq!(ask(&mut client, b"GET /a").await, b"ok");
    proxy.lose_answer(Request::containing("POST /b"));
    assert!(proxy.cut_is_armed());
    let mut bystander = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(ask(&mut bystander, b"POST /c").await, b"ok");
    assert_eq!(ask(&mut client, b"GET /d").await, b"ok");

    // The matching request reaches the server whole; its answer never reaches the client.
    client.write_all(b"POST /b").await.unwrap();
    assert_eq!(
        until_closed(&mut client, HANG).await.as_deref(),
        Some(&b""[..])
    );
    eventually("the server to receive the request", || {
        seen.lock().unwrap().ends_with(b"POST /b")
    })
    .await;
    assert_eq!(proxy.cuts(), 1);
    assert_eq!(proxy.lost_answers(), [b"ok".to_vec()]);
    assert!(!proxy.cut_is_armed(), "the cut was claimed");
    // It fired once: the bystander is answered still.
    assert_eq!(ask(&mut bystander, b"POST /b").await, b"ok");
}

#[tokio::test]
async fn lose_answer_finds_a_needle_split_across_writes() {
    let (upstream, _seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    proxy.lose_answer(Request::containing("POST /b"));
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    // The first half is answered, since it isn't the request yet.
    assert_eq!(ask(&mut client, b"xx POS").await, b"ok");
    client.write_all(b"T /b").await.unwrap();
    assert_eq!(
        until_closed(&mut client, HANG).await.as_deref(),
        Some(&b""[..])
    );
    assert_eq!(proxy.lost_answers().len(), 1);
}

#[tokio::test]
async fn disarm_stops_a_cut_of_either_kind() {
    let (upstream, _seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();

    proxy.cut_next_after(3);
    proxy.disarm();
    assert!(!proxy.cut_is_armed());
    assert_eq!(ask(&mut client, b"abcdef").await, b"ok");

    proxy.lose_answer(Request::containing("POST"));
    proxy.disarm();
    assert_eq!(ask(&mut client, b"POST /x").await, b"ok");

    // A byte cut a connection has claimed and not reached yet is stopped too.
    proxy.cut_next_after(10);
    assert_eq!(ask(&mut client, b"12345").await, b"ok");
    assert!(!proxy.cut_is_armed(), "claimed");
    proxy.disarm();
    assert_eq!(ask(&mut client, b"6789012345").await, b"ok");
    assert_eq!(proxy.cuts(), 0);
}

// ---- a SurrealDB-like RPC over WebSocket ----------------------------------------------------

/// A binary WebSocket frame of `payload`, masked as a client's are, or not, as a server's.
fn ws_frame(payload: &[u8], masked: bool) -> Vec<u8> {
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let mut f = vec![0x82];
    let bit = if masked { 0x80 } else { 0 };
    let len = payload.len();
    if len < 126 {
        f.push(bit | u8::try_from(len).unwrap());
    } else {
        f.push(bit | 0x7e);
        f.extend_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
    }
    if masked {
        f.extend_from_slice(&mask);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    } else {
        f.extend_from_slice(payload);
    }
    f
}

/// `{"id": id, "method": method}` in CBOR, as the SDK writes a request.
fn rpc_request(id: u8, method: &str) -> Vec<u8> {
    let mut m = vec![0xa2, 0x62, b'i', b'd', 0x18, id, 0x66];
    m.extend_from_slice(b"method");
    m.push(0x60 | u8::try_from(method.len()).unwrap());
    m.extend_from_slice(method.as_bytes());
    m
}

/// `{"result": null, "id": id}` in CBOR, as the server writes an answer.
fn rpc_answer(id: u8) -> Vec<u8> {
    let mut m = vec![0xa2, 0x66];
    m.extend_from_slice(b"result");
    m.extend_from_slice(&[0xf6, 0x62, b'i', b'd', 0x18, id]);
    m
}

/// A server that accepts a WebSocket upgrade, then reads request frames two at a time and
/// answers each pair in the other order, each answer a frame of its own: SurrealDB answers the
/// requests of one connection in any order.
async fn rpc_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let up = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
                if stream.write_all(up).await.is_err() {
                    return;
                }
                // Each request: a 2-byte header (short, masked), the mask, the payload; its id
                // is at payload byte 5.
                let mut ids = Vec::new();
                loop {
                    let mut h = [0_u8; 2];
                    if stream.read_exact(&mut h).await.is_err() {
                        return;
                    }
                    let len = usize::from(h[1] & 0x7f);
                    let mut rest = vec![0_u8; 4 + len];
                    if stream.read_exact(&mut rest).await.is_err() {
                        return;
                    }
                    let (mask, payload) = rest.split_at(4);
                    let id = payload[5] ^ mask[5 % 4];
                    ids.push(id);
                    if ids.len() == 2 {
                        for &id in ids.iter().rev() {
                            if stream
                                .write_all(&ws_frame(&rpc_answer(id), false))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        ids.clear();
                    }
                }
            });
        }
    });
    addr
}

const UPGRADE: &[u8] =
    b"GET /rpc HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";

/// Reads the server's upgrade answer, up to its blank line.
async fn read_head(stream: &mut TcpStream) {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
}

#[tokio::test]
async fn lose_answer_to_an_rpc_cuts_at_its_own_answer_and_forwards_the_others() {
    let upstream = rpc_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(UPGRADE).await.unwrap();
    read_head(&mut client).await;
    proxy.lose_answer(Request::surreal_rpc("commit"));

    // A commit, then a ping: the server answers the ping first, which comes through, and the
    // commit's answer is lost.
    let mut both = ws_frame(&rpc_request(7, "commit"), true);
    both.extend(ws_frame(&rpc_request(8, "health"), true));
    client.write_all(&both).await.unwrap();
    let got = until_closed(&mut client, HANG).await.expect("cut");
    assert_eq!(
        got,
        ws_frame(&rpc_answer(8), false),
        "the ping's answer only"
    );
    assert_eq!(proxy.lost_answers(), [ws_frame(&rpc_answer(7), false)]);
    assert_eq!(proxy.cuts(), 1);
}

#[tokio::test]
async fn an_rpc_before_the_targeted_one_is_answered_and_the_target_is_cut() {
    let upstream = rpc_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(UPGRADE).await.unwrap();
    read_head(&mut client).await;
    proxy.lose_answer(Request::surreal_rpc("commit"));

    // A ping, then a commit, answered commit first: the cut comes with the commit's answer,
    // and the ping's, after it, is lost with the connection.
    let mut both = ws_frame(&rpc_request(1, "health"), true);
    both.extend(ws_frame(&rpc_request(2, "commit"), true));
    client.write_all(&both).await.unwrap();
    let got = until_closed(&mut client, HANG).await.expect("cut");
    assert_eq!(got, b"");
    assert_eq!(proxy.lost_answers(), [ws_frame(&rpc_answer(2), false)]);
}

#[tokio::test]
async fn an_rpc_target_never_matches_plain_http() {
    let (upstream, _seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    proxy.lose_answer(Request::surreal_rpc("commit"));
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    let mut request = b"POST /rpc HTTP/1.1\r\n\r\n".to_vec();
    request.extend(ws_frame(&rpc_request(3, "commit"), true));
    assert_eq!(ask(&mut client, &request).await, b"ok");
    assert!(proxy.cut_is_armed());
}

// ---- SurrealDB 4.0.1's own framing: pings, fragments, text --------------------------------

/// `{"id": id, "result": h'00…'}` with `n` bytes of result, in CBOR: the keys in the order
/// SurrealDB 4.0.1 writes them (a `BTreeMap`, so `id` before `result`).
fn rpc_answer_id_first(id: u8, n: u8) -> Vec<u8> {
    let mut m = vec![0xa2, 0x62, b'i', b'd', 0x18, id, 0x66];
    m.extend_from_slice(b"result");
    m.extend_from_slice(&[0x58, n]);
    m.extend(std::iter::repeat_n(0_u8, usize::from(n)));
    m
}

/// A server that accepts a WebSocket upgrade, waits for the client's first frame bytes, then
/// writes `script` in pieces of `piece` bytes, each its own write, so the proxy reads it split
/// anywhere.
async fn scripted_server(script: Vec<u8>, piece: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        stream.set_nodelay(true).unwrap();
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read_exact(&mut byte).await.is_err() {
                return;
            }
            head.push(byte[0]);
        }
        let up = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        if stream.write_all(up).await.is_err() || stream.read_exact(&mut byte).await.is_err() {
            return;
        }
        for chunk in script.chunks(piece) {
            if stream.write_all(chunk).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Hold the connection open; the proxy's cut ends it.
        let mut sink = Vec::new();
        stream.read_to_end(&mut sink).await.ok();
    });
    addr
}

/// The server sends its own empty pings, between frames and between the fragments of one
/// message, and fragments a message over 64 KiB (SurrealDB 4.0.1's `server/src/rpc/socket.rs`).
/// The answer to the commit is cut at its first fragment, wherever the reads split it; what
/// came before it, a ping and another RPC's answer, is forwarded whole, and nothing after.
#[tokio::test]
async fn an_answer_in_fragments_is_cut_at_its_first_and_pings_around_it_are_no_answer() {
    let answer = rpc_answer_id_first(7, 40);
    let (first, rest) = answer.split_at(10);
    let ping = [0x89_u8, 0x00];
    let mut before = ping.to_vec();
    before.extend(ws_frame(&rpc_answer(8), false));
    let mut lost = vec![0x02, u8::try_from(first.len()).unwrap()]; // binary, not final
    lost.extend_from_slice(first);
    lost.extend(ping); // a ping between the fragments
    lost.extend([0x80, u8::try_from(rest.len()).unwrap()]); // continuation, final
    lost.extend_from_slice(rest);
    let mut script = before.clone();
    script.extend(&lost);

    for piece in [1, 2, 3, 5, 8, script.len()] {
        let proxy = FaultProxy::start(scripted_server(script.clone(), piece).await)
            .await
            .unwrap();
        let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
        client.write_all(UPGRADE).await.unwrap();
        read_head(&mut client).await;
        proxy.lose_answer(Request::surreal_rpc("commit"));
        // The commit in two fragments, its id and method in the first, masked as a client's.
        let request = rpc_request(7, "commit");
        let mut sent = ws_frame(&request, true);
        sent[0] = 0x02; // binary, not final
        sent.extend([0x80, 0x80 | 1, 1, 2, 3, 4, 0x80 ^ 1]); // a final continuation of one byte
        client.write_all(&sent).await.unwrap();
        let got = until_closed(&mut client, HANG).await.expect("cut");
        assert_eq!(
            got, before,
            "pieces of {piece}: the ping and the other answer only"
        );
        assert_eq!(proxy.cuts(), 1, "pieces of {piece}");
        let kept = proxy.lost_answers();
        assert_eq!(kept.len(), 1);
        assert!(
            lost.starts_with(&kept[0]) && kept[0].len() >= 2 + first.len(),
            "pieces of {piece}: the first fragment, at least, was lost: {:?}",
            kept[0]
        );
    }
}

/// An RPC sent as JSON in a text frame, as an SDK that changed its format might: no cut is
/// claimed, so a test that checks its cut fired fails, rather than passing on a cut that
/// landed somewhere else.
#[tokio::test]
async fn an_rpc_in_a_text_frame_claims_no_cut() {
    let upstream = rpc_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    client.write_all(UPGRADE).await.unwrap();
    read_head(&mut client).await;
    proxy.lose_answer(Request::surreal_rpc("commit"));
    let json = br#"{"id":7,"method":"commit"}"#;
    let mut frame = ws_frame(json, true);
    frame[0] = 0x81; // text
    // Send a second frame so `rpc_server` answers both (the text frame's id byte is `json[5]`,
    // which doesn't matter here); receiving both answers proves the text frame crossed the proxy
    // without claiming the cut or closing the connection.
    let mut both = frame;
    both.extend(ws_frame(&rpc_request(8, "health"), true));
    client.write_all(&both).await.unwrap();
    let mut expected = ws_frame(&rpc_answer(8), false);
    expected.extend(ws_frame(&rpc_answer(json[5]), false));
    let mut back = vec![0_u8; expected.len()];
    tokio::time::timeout(HANG, client.read_exact(&mut back))
        .await
        .expect("both answers arrived in time")
        .unwrap();
    assert_eq!(back, expected);
    assert!(proxy.cut_is_armed(), "nothing matched");
    assert_eq!(proxy.cuts(), 0);
}

/// `{"id": id, "method": "query", "params": [text]}` in CBOR, as the SDK sends a query.
fn rpc_query(id: u8, text: &str) -> Vec<u8> {
    let mut m = rpc_request(id, "query");
    m[0] = 0xa3;
    m.push(0x66);
    m.extend_from_slice(b"params");
    m.extend_from_slice(&[0x81, 0x78, u8::try_from(text.len()).unwrap()]);
    m.extend_from_slice(text.as_bytes());
    m
}

/// A cut after a request is keyed on the request, not on what came before it: a ping and a
/// read on the same connection, sent after the arming, don't move it. The server gets the
/// whole query and nothing after it, and the client is closed with no answer.
#[tokio::test]
async fn cut_after_a_query_forwards_it_whole_and_nothing_after_whatever_came_before() {
    let (upstream, seen) = recording_server().await;
    let proxy = FaultProxy::start(upstream).await.unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(ask(&mut client, UPGRADE).await, b"ok");
    proxy.cut_after(Request::surreal_query("CREATE probe:slow"));

    let mut before = ws_frame(&rpc_request(1, "health"), true);
    before.extend(ws_frame(&rpc_query(2, "SELECT * FROM probe"), true));
    assert_eq!(ask(&mut client, &before).await, b"ok");
    assert!(proxy.cut_is_armed(), "neither is the query");
    let query = ws_frame(&rpc_query(3, "SLEEP 100ms; CREATE probe:slow"), true);
    let mut rest = query.clone();
    rest.extend(ws_frame(&rpc_request(4, "health"), true));
    client.write_all(&rest).await.unwrap();
    assert_eq!(
        until_closed(&mut client, HANG).await.as_deref(),
        Some(&b""[..])
    );
    let mut expected = UPGRADE.to_vec();
    expected.extend(&before);
    expected.extend(&query);
    eventually("the server to receive the query", || {
        *seen.lock().unwrap() == expected
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*seen.lock().unwrap(), expected, "nothing after the query");
    assert_eq!(proxy.cuts(), 1);
    assert!(!proxy.cut_is_armed());
}

// ---- the request gate ----------------------------------------------------------------------

/// A gated request is held until the test releases it: the server gets none of it, the
/// frames before it and another connection's traffic go through, and the counters show it
/// arrived first and went through after the release.
#[tokio::test]
async fn a_gated_request_is_held_until_released_and_other_traffic_passes() {
    let (upstream, seen) = recording_server().await;
    let (proxy, gate) = FaultProxy::start_gated(upstream, Request::surreal_rpc("commit"))
        .await
        .unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(ask(&mut client, UPGRADE).await, b"ok");
    let ping = ws_frame(&rpc_request(1, "health"), true);
    assert_eq!(ask(&mut client, &ping).await, b"ok");
    assert_eq!(gate.arrived(), 0, "a ping isn't held");

    let commit = ws_frame(&rpc_request(2, "commit"), true);
    client.write_all(&commit).await.unwrap();
    eventually("the commit to reach the gate", || gate.arrived() == 1).await;
    let mut other = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(ask(&mut other, b"plain").await, b"ok");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut before = UPGRADE.to_vec();
    before.extend(&ping);
    before.extend(b"plain");
    assert_eq!(
        *seen.lock().unwrap(),
        before,
        "none of the commit went through"
    );
    assert_eq!(gate.forwarded(), 0);

    gate.release(1);
    let mut back = vec![0_u8; 2];
    tokio::time::timeout(HANG, client.read_exact(&mut back))
        .await
        .expect("the released commit was answered in time")
        .unwrap();
    assert_eq!(back, b"ok");
    let mut after = before;
    after.extend(&commit);
    assert_eq!(*seen.lock().unwrap(), after);
    eventually("the commit to be forwarded", || gate.forwarded() >= 1).await;
    assert_eq!((gate.arrived(), gate.forwarded()), (1, 1));
    assert_eq!(proxy.cuts(), 0);
}

/// Each released permit lets one held request through, whichever connection holds it.
#[tokio::test]
async fn each_release_lets_one_held_request_through() {
    let (upstream, seen) = recording_server().await;
    let (proxy, gate) = FaultProxy::start_gated(upstream, Request::surreal_rpc("commit"))
        .await
        .unwrap();
    let mut clients = Vec::new();
    for id in [1, 2] {
        let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
        assert_eq!(ask(&mut client, UPGRADE).await, b"ok");
        client
            .write_all(&ws_frame(&rpc_request(id, "commit"), true))
            .await
            .unwrap();
        clients.push(client);
    }
    eventually("both commits to reach the gate", || gate.arrived() == 2).await;
    let upgrades = seen.lock().unwrap().len();
    assert_eq!(upgrades, 2 * UPGRADE.len(), "neither commit went through");

    let commit = ws_frame(&rpc_request(1, "commit"), true).len();

    gate.release(1);
    eventually("one commit to go through", || gate.forwarded() == 1).await;
    eventually("the server to receive the first commit", || {
        seen.lock().unwrap().len() >= upgrades + commit
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gate.forwarded(), 1, "one permit, one commit");
    assert_eq!(seen.lock().unwrap().len(), upgrades + commit);

    gate.release(1);
    eventually("the other commit to go through", || gate.forwarded() == 2).await;
    eventually("the server to receive both commits", || {
        seen.lock().unwrap().len() >= upgrades + 2 * commit
    })
    .await;
    assert_eq!(seen.lock().unwrap().len(), upgrades + 2 * commit);
}

/// A cut armed on the gated request takes priority: the request goes through at once and
/// the connection is cut, and the gate never counts it.
#[tokio::test]
async fn a_cut_on_a_gated_request_goes_ahead_of_the_gate() {
    let (upstream, seen) = recording_server().await;
    let (proxy, gate) = FaultProxy::start_gated(upstream, Request::surreal_rpc("commit"))
        .await
        .unwrap();
    let mut client = TcpStream::connect(proxy.addr()).await.unwrap();
    assert_eq!(ask(&mut client, UPGRADE).await, b"ok");
    proxy.cut_after(Request::surreal_rpc("commit"));

    let commit = ws_frame(&rpc_request(3, "commit"), true);
    client.write_all(&commit).await.unwrap();
    assert_eq!(
        until_closed(&mut client, HANG).await.as_deref(),
        Some(&b""[..])
    );
    let mut expected = UPGRADE.to_vec();
    expected.extend(&commit);
    eventually("the server to receive the commit", || {
        *seen.lock().unwrap() == expected
    })
    .await;
    assert_eq!(proxy.cuts(), 1);
    assert_eq!((gate.arrived(), gate.forwarded()), (0, 0));
}
