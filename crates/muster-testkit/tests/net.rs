//! `RefusingPort`: a held port that refuses connections and can't be given to another listener.

use std::io::ErrorKind;

use muster_testkit::net::RefusingPort;

#[test]
fn a_refusing_port_cant_be_bound_while_it_is_held() {
    let port = RefusingPort::hold();
    // Without `SO_REUSEADDR`, which is as much as macOS holds a port against.
    let other = tokio::net::TcpSocket::new_v4().unwrap();
    let e = other.bind(port.addr()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::AddrInUse, "{e}");
}

#[test]
fn a_refusing_port_refuses_a_connection() {
    let port = RefusingPort::hold();
    let e = std::net::TcpStream::connect(port.addr()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e}");
    assert_eq!(port.url(), format!("http://{}", port.addr()));
}
