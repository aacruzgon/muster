//! Loopback ports for tests: [`RefusingPort`], a server that is down.

use std::net::{Ipv4Addr, SocketAddr};

/// A loopback port that refuses connections, and is held for as long as this lives, so that
/// no other test's listener is given it. A port that was bound and then freed isn't refused
/// for sure: under load another listener takes it, and answers.
#[derive(Debug)]
pub struct RefusingPort {
    addr: SocketAddr,
    _held: Held,
}

/// A socket that is bound to the port and never listens.
#[cfg(not(target_os = "macos"))]
type Held = tokio::net::TcpSocket;

/// Both ends of a connection, one of which has the port, and doesn't listen on it. A socket
/// that is only bound won't do on macOS, which drops a connection to one instead of refusing
/// it.
#[cfg(target_os = "macos")]
type Held = (std::net::TcpStream, std::net::TcpStream);

impl RefusingPort {
    /// Takes a port from the operating system and holds it.
    ///
    /// # Panics
    ///
    /// When no port can be bound.
    #[cfg(not(target_os = "macos"))]
    pub fn hold() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket
            .bind((Ipv4Addr::LOCALHOST, 0).into())
            .expect("a loopback port");
        Self {
            addr: socket.local_addr().expect("its address"),
            _held: socket,
        }
    }

    /// Takes a port from the operating system and holds it.
    ///
    /// # Panics
    ///
    /// When no port can be bound.
    #[cfg(target_os = "macos")]
    pub fn hold() -> Self {
        let listener =
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
        let near = std::net::TcpStream::connect(listener.local_addr().expect("its address"))
            .expect("a connection to it");
        let (far, _) = listener.accept().expect("the other end");
        Self {
            addr: near.local_addr().expect("its address"),
            _held: (near, far),
        }
    }

    /// The port's address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Where a server would be, `http://127.0.0.1:PORT`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}
