//! SurrealDB's HTTP API, for the two admin jobs the store has no call for: `define-users`,
//! which runs `DEFINE` statements as root, and `verify`, which reads rows as the database
//! holds them, broken ones included. SurrealDB listens only on loopback, so the requests are
//! plain HTTP (docs/security.md, "SurrealDB credentials").

use std::time::Duration;

use axum::http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use muster_core::ExitCode;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// How long a sign-in may take.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a query may take: `verify` reads whole tables.
const QUERY_TIMEOUT: Duration = Duration::from_mins(10);
/// The longest answer read. Most admin queries ask for counts and ids; `verify` reads tables in
/// pages, and halves one that is longer than this.
pub(crate) const MAX_ANSWER: usize = 16 * 1024 * 1024;

/// Where SurrealDB listens, from `musterd.toml`'s `database_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    authority: String,
}

/// A database address the admin commands can't use.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("database_url {0:?} isn't ws://host:port or http://host:port")]
pub(crate) struct BadEndpoint(pub(crate) String);

impl Endpoint {
    /// Reads `ws://host:port`, or `http://host:port`, with an optional path, which is
    /// ignored. TLS isn't spoken, and credentials in the address are refused.
    pub(crate) fn parse(url: &str) -> Result<Self, BadEndpoint> {
        let bad = || BadEndpoint(url.to_owned());
        let rest = url
            .strip_prefix("ws://")
            .or_else(|| url.strip_prefix("http://"))
            .ok_or_else(bad)?;
        let authority = rest.split('/').next().unwrap_or_default();
        let (host, port) = authority.rsplit_once(':').ok_or_else(bad)?;
        if host.is_empty() || authority.contains('@') || port.parse::<u16>().is_err() {
            return Err(bad());
        }
        Ok(Self {
            authority: authority.to_owned(),
        })
    }

    /// The address of a server on loopback `port`.
    pub(crate) fn loopback(port: u16) -> Self {
        Self {
            authority: format!("127.0.0.1:{port}"),
        }
    }

    /// `http://host:port`, the form `surreal export` and `surreal import` take: 4.0.1
    /// refuses both over `ws://` (docs/spikes/p0-3.md).
    pub(crate) fn http_url(&self) -> String {
        format!("http://{}", self.authority)
    }
}

/// Why a request to SurrealDB failed. No variant holds a password, a token or the query's
/// text.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SqlError {
    /// The configured address can't be used.
    #[error(transparent)]
    Endpoint(#[from] BadEndpoint),
    /// The server couldn't be reached, or the exchange failed.
    #[error("can't reach SurrealDB at {url}")]
    Unreachable {
        /// The address.
        url: String,
        /// What went wrong.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The server didn't answer in time.
    #[error("SurrealDB at {url} didn't answer in time")]
    TimedOut {
        /// The address.
        url: String,
    },
    /// The answer is longer than [`MAX_ANSWER`], so the rest of it wasn't read.
    #[error(
        "SurrealDB answered with more than the {} MiB an admin command reads",
        MAX_ANSWER >> 20
    )]
    TooLarge,
    /// The sign-in was refused.
    #[error("SurrealDB refused the sign-in of {user} (HTTP {status})")]
    SignIn {
        /// The user.
        user: String,
        /// The HTTP status.
        status: u16,
    },
    /// The whole request was refused, such as one that doesn't parse.
    #[error("SurrealDB refused the request (HTTP {status})")]
    Refused {
        /// The HTTP status.
        status: u16,
    },
    /// A statement failed.
    #[error("statement {index} failed: {message}")]
    Statement {
        /// Its place in the request, from 0.
        index: usize,
        /// What the server said.
        message: String,
    },
    /// An answer that isn't what the HTTP API sends.
    #[error("unexpected answer from SurrealDB")]
    Unexpected,
}

impl SqlError {
    /// The exit code an admin command ends in.
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Unreachable { .. } | Self::TimedOut { .. } | Self::SignIn { .. } => {
                ExitCode::Unreachable
            }
            Self::Endpoint(_) | Self::Refused { .. } | Self::Statement { .. } => ExitCode::BadInput,
            Self::TooLarge | Self::Unexpected => ExitCode::Internal,
        }
    }
}

/// A signed-in session with the HTTP API, on a namespace and database when it has them.
pub(crate) struct Sql {
    endpoint: Endpoint,
    token: String,
    scope: Option<(String, String)>,
    /// The longest answer read: [`MAX_ANSWER`], but for a test.
    max_answer: usize,
}

impl std::fmt::Debug for Sql {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sql")
            .field("endpoint", &self.endpoint)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl Sql {
    /// Signs in as a root user, on no namespace.
    pub(crate) async fn root(
        endpoint: &Endpoint,
        user: &str,
        password: &str,
    ) -> Result<Self, SqlError> {
        let credentials = serde_json::json!({"user": user, "pass": password});
        let token = sign_in(endpoint, user, &credentials).await?;
        Ok(Self {
            endpoint: endpoint.clone(),
            token,
            scope: None,
            max_answer: MAX_ANSWER,
        })
    }

    /// Signs in as a user of `namespace`'s `database`, on it.
    pub(crate) async fn database(
        endpoint: &Endpoint,
        namespace: &str,
        database: &str,
        user: &str,
        password: &str,
    ) -> Result<Self, SqlError> {
        let credentials = serde_json::json!({
            "ns": namespace,
            "db": database,
            "user": user,
            "pass": password,
        });
        let token = sign_in(endpoint, user, &credentials).await?;
        Ok(Self {
            endpoint: endpoint.clone(),
            token,
            scope: None,
            max_answer: MAX_ANSWER,
        }
        .on(namespace, database))
    }

    /// The same session, on `namespace`'s `database`.
    pub(crate) fn on(mut self, namespace: &str, database: &str) -> Self {
        self.scope = Some((namespace.to_owned(), database.to_owned()));
        self
    }

    /// The same session, reading no answer over `bytes`: a small database is then as large to a
    /// test as a large one is to [`MAX_ANSWER`].
    #[cfg(test)]
    pub(crate) fn answers_up_to(mut self, bytes: usize) -> Self {
        self.max_answer = bytes;
        self
    }

    /// Runs `query` and returns each statement's result.
    ///
    /// # Errors
    /// [`SqlError::Statement`] for the first statement that failed; the others when the
    /// request itself fails.
    pub(crate) async fn query(&self, query: &str) -> Result<Vec<Value>, SqlError> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/sql")
            .header(header::CONTENT_TYPE, "text/plain")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token));
        if let Some((namespace, database)) = &self.scope {
            request = request
                .header("Surreal-NS", namespace)
                .header("Surreal-DB", database);
        }
        let most = (self.max_answer, QUERY_TIMEOUT);
        let (status, body) = send(&self.endpoint, request, query.to_owned(), most).await?;
        if status != StatusCode::OK {
            return Err(SqlError::Refused {
                status: status.as_u16(),
            });
        }
        statements(&body)
    }
}

/// Each statement's result from a `/sql` answer.
fn statements(body: &[u8]) -> Result<Vec<Value>, SqlError> {
    let Ok(Value::Array(statements)) = serde_json::from_slice::<Value>(body) else {
        return Err(SqlError::Unexpected);
    };
    statements
        .into_iter()
        .enumerate()
        .map(|(index, mut statement)| {
            let result = statement
                .get_mut("result")
                .map(Value::take)
                .unwrap_or_default();
            match statement.get("status").and_then(Value::as_str) {
                Some("OK") => Ok(result),
                _ => Err(SqlError::Statement {
                    index,
                    message: result
                        .as_str()
                        .map_or_else(|| result.to_string(), str::to_owned),
                }),
            }
        })
        .collect()
}

async fn sign_in(endpoint: &Endpoint, user: &str, credentials: &Value) -> Result<String, SqlError> {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/signin")
        .header(header::CONTENT_TYPE, "application/json");
    let most = (MAX_ANSWER, SIGN_IN_TIMEOUT);
    let (status, body) = send(endpoint, request, credentials.to_string(), most).await?;
    if status != StatusCode::OK {
        return Err(SqlError::SignIn {
            user: user.to_owned(),
            status: status.as_u16(),
        });
    }
    serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|answer| answer.get("token")?.as_str().map(str::to_owned))
        .ok_or(SqlError::Unexpected)
}

/// One request on a connection of its own, for an answer of at most so many bytes within so long.
async fn send(
    endpoint: &Endpoint,
    request: axum::http::request::Builder,
    body: String,
    (max_answer, within): (usize, Duration),
) -> Result<(StatusCode, Bytes), SqlError> {
    let unreachable = |source: Box<dyn std::error::Error + Send + Sync>| SqlError::Unreachable {
        url: endpoint.http_url(),
        source,
    };
    let request = request
        .header(header::HOST, &endpoint.authority)
        .header(header::ACCEPT, "application/json")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| unreachable(e.into()))?;
    let exchange = async {
        let stream = TcpStream::connect(&endpoint.authority)
            .await
            .map_err(|e| unreachable(e.into()))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| unreachable(e.into()))?;
        // The connection ends when `sender` is dropped, or on an error that the request
        // reports.
        let driver = tokio::spawn(connection);
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| unreachable(e.into()))?;
        let status = response.status();
        let body = Limited::new(response.into_body(), max_answer)
            .collect()
            .await
            .map_err(|e| {
                if e.is::<LengthLimitError>() {
                    SqlError::TooLarge
                } else {
                    unreachable(e)
                }
            })?
            .to_bytes();
        drop(sender);
        driver.abort();
        Ok((status, body))
    };
    timeout(within, exchange)
        .await
        .map_err(|_| SqlError::TimedOut {
            url: endpoint.http_url(),
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_url_gives_the_http_address() {
        for url in [
            "ws://127.0.0.1:8000",
            "ws://127.0.0.1:8000/",
            "ws://127.0.0.1:8000/rpc",
            "http://127.0.0.1:8000",
        ] {
            assert_eq!(
                Endpoint::parse(url).unwrap().http_url(),
                "http://127.0.0.1:8000",
                "{url}"
            );
        }
        assert_eq!(
            Endpoint::parse("ws://[::1]:8000").unwrap().http_url(),
            "http://[::1]:8000"
        );
        assert_eq!(
            Endpoint::loopback(23_001),
            Endpoint::parse("http://127.0.0.1:23001").unwrap()
        );
    }

    #[test]
    fn an_address_that_isnt_plain_http_or_ws_with_a_port_is_refused() {
        for url in [
            "",
            "127.0.0.1:8000",
            "wss://127.0.0.1:8000",
            "https://127.0.0.1:8000",
            "ws://127.0.0.1",
            "ws://:8000",
            "ws://127.0.0.1:port",
            "ws://127.0.0.1:70000",
            "ws://root:secret@127.0.0.1:8000",
            "mem://",
        ] {
            assert_eq!(
                Endpoint::parse(url),
                Err(BadEndpoint(url.to_owned())),
                "{url}"
            );
        }
    }

    /// Answers one request on a loopback port with a body of `length` bytes.
    async fn answering(length: usize) -> Endpoint {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _read = stream.read(&mut request).await.unwrap();
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {length}\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            // The client hangs up on a body it won't take.
            let _sent = stream.write_all(&vec![b' '; length]).await;
        });
        Endpoint::loopback(port)
    }

    #[tokio::test]
    async fn an_answer_over_the_limit_says_so_and_not_that_the_server_is_gone() {
        let ask = async |length| {
            let endpoint = answering(length).await;
            let request = Request::builder().method(Method::POST).uri("/sql");
            let most = (MAX_ANSWER, SIGN_IN_TIMEOUT);
            send(&endpoint, request, String::new(), most).await
        };
        let (_, body) = ask(MAX_ANSWER).await.unwrap();
        assert_eq!(body.len(), MAX_ANSWER);
        let error = ask(MAX_ANSWER + 1).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "SurrealDB answered with more than the 16 MiB an admin command reads"
        );
        assert_eq!(error.exit_code(), ExitCode::Internal);
    }

    #[test]
    fn the_first_failed_statement_is_reported() {
        let ok = br#"[{"status":"OK","result":[1]},{"status":"OK","result":null}]"#;
        assert_eq!(
            statements(ok).unwrap(),
            [serde_json::json!([1]), Value::Null]
        );
        let failed = br#"[{"status":"OK","result":1},{"status":"ERR","result":"no"},{"status":"ERR","result":"later"}]"#;
        match statements(failed).unwrap_err() {
            SqlError::Statement { index, message } => {
                assert_eq!((index, message.as_str()), (1, "no"));
            }
            other => panic!("{other}"),
        }
        // An object, as a refused request answers, isn't a list of results; nor is a
        // statement with no status a success.
        assert!(matches!(
            statements(br#"{"code":400}"#),
            Err(SqlError::Unexpected)
        ));
        assert!(matches!(
            statements(br#"[{"result":1}]"#),
            Err(SqlError::Statement { index: 0, .. })
        ));
    }
}
