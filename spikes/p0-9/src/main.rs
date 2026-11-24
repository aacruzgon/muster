//! P0.9: bind a TCP listener to an address before it exists, with IP_FREEBIND.
//!
//! Usage:
//!   p0-9-freebind bind   <addr> <port> freebind|plain    try to bind, print the result, exit
//!   p0-9-freebind listen <addr> <port> freebind|plain [N]  bind, listen, print each accepted
//!                                                          connection, exit after N (default: forever)
//!
//! `bind` and `listen` use the same function, `bind_listener`, that musterd's bind would use.

use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::process::ExitCode;

use socket2::{Domain, Socket, Type};

/// Bind and listen on `addr`; with `freebind`, set IP_FREEBIND first (Linux only).
fn bind_listener(addr: SocketAddr, freebind: bool) -> std::io::Result<TcpListener> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    if freebind {
        #[cfg(target_os = "linux")]
        socket.set_freebind_v4(true)?; // setsockopt(IPPROTO_IP, IP_FREEBIND, 1)
        #[cfg(not(target_os = "linux"))]
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "IP_FREEBIND is Linux-only",
        ));
    }
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    Ok(socket.into())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!(
            "usage: {} bind|listen <addr> <port> freebind|plain [N]",
            args[0]
        );
        return ExitCode::from(2);
    }
    let addr: SocketAddr = format!("{}:{}", args[2], args[3])
        .parse()
        .expect("addr:port");
    let freebind = args[4] == "freebind";
    let listener = match bind_listener(addr, freebind) {
        Ok(l) => l,
        Err(e) => {
            println!("bind {addr} ({}): FAILED: {e}", args[4]);
            return ExitCode::from(1);
        }
    };
    println!("bind {addr} ({}): ok", args[4]);
    if args[1] == "bind" {
        return ExitCode::SUCCESS;
    }
    let limit: Option<u32> = args.get(5).and_then(|n| n.parse().ok());
    std::io::stdout().flush().ok();
    for (seen, conn) in listener.incoming().enumerate() {
        match conn {
            Ok(s) => println!(
                "accepted: peer {} -> local {}",
                s.peer_addr().unwrap(),
                s.local_addr().unwrap()
            ),
            Err(e) => println!("accept failed: {e}"),
        }
        std::io::stdout().flush().ok();
        if limit.is_some_and(|n| seen + 1 >= n as usize) {
            break;
        }
    }
    ExitCode::SUCCESS
}
