//! A server that keeps its connections open between requests, as `musterd` does, and records
//! which connection each request came on. The helper's tests use it, in the library and in
//! `tests/helper.rs`.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// One request, as it arrived.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    /// Which of the server's connections it came on, from 0.
    pub(crate) connection: usize,
    /// The request line and the headers.
    pub(crate) head: String,
    pub(crate) body: Vec<u8>,
}

impl Seen {
    /// The request line's method and target.
    pub(crate) fn line(&self) -> &str {
        let line = self.head.lines().next().unwrap_or_default();
        line.strip_suffix(" HTTP/1.1").unwrap_or(line)
    }

    /// The header `name`, given in lower case.
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

/// What the server does with a request.
#[derive(Debug, Clone)]
pub(crate) enum Reply {
    /// Answers with this status and JSON body, and keeps the connection.
    Answer(u16, String),
    /// Closes the connection without an answer.
    HangUp,
}

/// 200 with this body.
pub(crate) fn ok(body: &str) -> Reply {
    Reply::Answer(200, body.to_owned())
}

type Rule = Arc<dyn Fn(usize, &Seen) -> Reply + Send + Sync>;

/// The server. It stops when it is dropped.
pub(crate) struct Keeping {
    pub(crate) address: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    open: Arc<Mutex<Vec<TcpStream>>>,
    stopping: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Keeping {
    /// Answers each request with what `rule` gives for it and for how many came before it. The
    /// rule runs on the connection's own thread, so it may wait.
    pub(crate) fn start(rule: impl Fn(usize, &Seen) -> Reply + Send + Sync + 'static) -> Self {
        Self::on("127.0.0.1:0".parse().unwrap(), rule)
    }

    /// As [`Keeping::start`], at `address`: where another was before.
    pub(crate) fn on(
        address: SocketAddr,
        rule: impl Fn(usize, &Seen) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind(address).unwrap();
        let address = listener.local_addr().unwrap();
        let rule: Rule = Arc::new(rule);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let open = Arc::new(Mutex::new(Vec::new()));
        let stopping = Arc::new(AtomicBool::new(false));
        let accepting = {
            let (seen, open, stopping) =
                (Arc::clone(&seen), Arc::clone(&open), Arc::clone(&stopping));
            std::thread::spawn(move || {
                for (connection, stream) in listener.incoming().flatten().enumerate() {
                    if stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    open.lock().unwrap().push(stream.try_clone().unwrap());
                    let (seen, rule) = (Arc::clone(&seen), Arc::clone(&rule));
                    std::thread::spawn(move || {
                        serve(&stream, connection, &seen, &*rule);
                        // Its clone in `open` would keep it open.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    });
                }
            })
        };
        Self {
            address,
            seen,
            open,
            stopping,
            accepting: Some(accepting),
        }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The requests so far, in the order they arrived.
    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Closes the listener and every connection, as a restart does.
    pub(crate) fn stop(&mut self) {
        let Some(accepting) = self.accepting.take() else {
            return;
        };
        self.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        accepting.join().unwrap();
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for Keeping {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve(
    stream: &TcpStream,
    connection: usize,
    log: &Mutex<Vec<Seen>>,
    rule: &(dyn Fn(usize, &Seen) -> Reply + Send + Sync),
) {
    let mut reader = BufReader::new(stream);
    while let Some(seen) = request(&mut reader, connection) {
        let before = {
            let mut log = log.lock().unwrap();
            log.push(seen.clone());
            log.len() - 1
        };
        let Reply::Answer(status, body) = rule(before, &seen) else {
            return;
        };
        let answer = format!(
            "HTTP/1.1 {status} Answered\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nMuster-API-Version: 1\r\nMuster-Min-CLI-Version: 0.1.0\r\n\
             \r\n{body}",
            body.len()
        );
        if (&*stream).write_all(answer.as_bytes()).is_err() {
            return;
        }
    }
}

/// The next request on the connection, or none at its end.
fn request(reader: &mut BufReader<&TcpStream>, connection: usize) -> Option<Seen> {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim_end().is_empty() {
            break;
        }
        head.push_str(&line);
    }
    let mut seen = Seen {
        connection,
        head,
        body: Vec::new(),
    };
    if seen.header("transfer-encoding") == Some("chunked") {
        // The one body the CLI sends so is the empty one of a write without a body.
        let mut end = [0; 5];
        reader.read_exact(&mut end).ok()?;
        assert_eq!(&end, b"0\r\n\r\n");
    }
    let length = seen
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    seen.body.resize(length, 0);
    reader.read_exact(&mut seen.body).ok()?;
    Some(seen)
}
