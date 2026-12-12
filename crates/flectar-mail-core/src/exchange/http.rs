//! A small HTTP/1.1 client for Exchange, with the NTLM sign-in answered on
//! every connection.
//!
//! NTLM authenticates a connection, not a session ([MS-NLMP] 3.1.5): a
//! request on a fresh connection is challenged again, so the handshake runs
//! on the connection that carries the request. HTTP/1.1 is the only version
//! used, because IIS does not accept Windows authentication over HTTP/2.
//!
//! The request and response shapes follow [MS-OXWSCORE] and RFC 9112.
//!
//! [MS-NLMP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-nlmp/
//! [MS-OXWSCORE]: https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwscore/
//! RFC 9112: https://www.rfc-editor.org/rfc/rfc9112

use crate::error::{CoreError, Result};
use crate::net::{proxy, tls};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ntlmclient::{Credentials, Flags, Message, NegotiateMessage};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Bound for one EWS request, sign-in included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// EWS responses are XML mail data; bound one like other network replies.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
/// A reply head is a few hundred bytes; a server that sends more is broken.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Redirects followed during one sign-in.
const MAX_REDIRECTS: usize = 3;

/// An EWS endpoint and the account sign-in used on it.
pub struct ExchangeHttp {
    owner: proxy::Owner,
    url: url::Url,
    host: String,
    port: u16,
    host_header: String,
    credentials: Credentials,
    workstation: String,
}

impl ExchangeHttp {
    /// The client of `url`, signing in as `username` (`DOMAIN\user`,
    /// `user@domain`, or a bare user name). `owner` picks the proxy.
    pub fn new(
        owner: proxy::Owner,
        url: &str,
        username: &str,
        password: &str,
    ) -> Result<Self> {
        let url = url::Url::parse(url.trim())
            .map_err(|error| CoreError::Network(format!("EWS endpoint: {error}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| CoreError::Network("EWS endpoint has no host".into()))?
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| CoreError::Network("EWS endpoint has no port".into()))?;
        let (domain, user) = split_login(username);
        Ok(Self {
            owner,
            host_header: match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.clone(),
            },
            host,
            port,
            url,
            credentials: Credentials {
                username: user,
                password: password.to_owned(),
                domain,
            },
            workstation: hostname::get()
                .ok()
                .and_then(|name| name.into_string().ok())
                .unwrap_or_default(),
        })
    }

    /// The endpoint this client talks to.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// Signs in once and drops the connection: the check that an account's
    /// sign-in works before its first operation.
    pub async fn check(&self) -> Result<()> {
        let request = async {
            let mut connection = self.open().await?;
            self.sign_in(&mut connection).await
        };
        tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| CoreError::Network("EWS sign-in timed out".into()))?
    }

    /// Posts one EWS request, signing in on its connection first.
    pub async fn post(&self, body: &[u8]) -> Result<Reply> {
        let request = async {
            let mut connection = self.open().await?;
            self.post_on(&mut connection, body).await
        };
        tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| CoreError::Network("EWS request timed out".into()))?
    }

    /// Posts one EWS request on an open connection, signing in there first.
    async fn post_on<S>(&self, connection: &mut Connection<S>, body: &[u8]) -> Result<Reply>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        self.sign_in(connection).await?;
        let mut reply = self.send(connection, body).await?;
        // The connection may have been dropped between requests, and a
        // fresh one is challenged again: answer and repeat once.
        if reply.status == 401 {
            self.sign_in(connection).await?;
            reply = self.send(connection, body).await?;
        }
        if reply.status == 401 {
            return Err(CoreError::Auth(
                "EWS: the server asked to sign in again".into(),
            ));
        }
        Ok(reply)
    }

    /// A connection to the endpoint, through the account's proxy.
    async fn open(&self) -> Result<Connection<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>> {
        let connector = tls::connector("")?;
        let tcp = proxy::connect_for(self.owner, "https", &self.host, self.port)
            .await
            .map_err(|error| CoreError::Network(format!("EWS connection: {error}")))?;
        let stream = tls::handshake(&connector, tcp, &self.host)
            .await
            .map_err(|error| CoreError::Network(format!("EWS TLS: {error}")))?;
        Ok(Connection::new(stream))
    }

    /// The NTLM negotiate/challenge/authenticate exchange on `connection`.
    async fn sign_in<S>(&self, connection: &mut Connection<S>) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut url = self.url.clone();
        let mut redirects = 0;
        let challenge = loop {
            let path = path_and_query(&url);
            let reply = connection
                .request(
                    "GET",
                    &path,
                    &self.host_header,
                    &[("Authorization", format!("NTLM {}", self.negotiate()?))],
                    None,
                )
                .await
                .map_err(|error| CoreError::Network(format!("EWS sign-in: {error}")))?;
            if is_redirect(reply.status) {
                url = self.redirect(&url, &reply)?;
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(CoreError::Auth(
                        "EWS sign-in redirected too many times".into(),
                    ));
                }
                continue;
            }
            break reply;
        };
        let challenge = challenge
            .headers("www-authenticate")
            .find_map(ntlm_challenge)
            .ok_or_else(|| {
                CoreError::Auth(format!(
                    "EWS sign-in at {} did not offer NTLM (HTTP {})",
                    self.url, challenge.status
                ))
            })?;
        let authenticate = self.authenticate(challenge)?;
        let path = path_and_query(&url);
        let reply = connection
            .request(
                "GET",
                &path,
                &self.host_header,
                &[("Authorization", format!("NTLM {authenticate}"))],
                None,
            )
            .await
            .map_err(|error| CoreError::Network(format!("EWS sign-in: {error}")))?;
        if reply.status == 401 {
            return Err(CoreError::Auth(
                "EWS sign-in was refused (HTTP 401)".into(),
            ));
        }
        if !reply.is_success() && !is_redirect(reply.status) {
            return Err(CoreError::Auth(format!(
                "EWS sign-in was refused (HTTP {})",
                reply.status
            )));
        }
        Ok(())
    }

    /// Posts one SOAP body on an authenticated connection.
    async fn send<S>(&self, connection: &mut Connection<S>, body: &[u8]) -> Result<Reply>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let path = path_and_query(&self.url);
        connection
            .request(
                "POST",
                &path,
                &self.host_header,
                &[("Content-Type", "text/xml; charset=utf-8".to_string())],
                Some(body),
            )
            .await
            .map_err(|error| CoreError::Network(format!("EWS request: {error}")))
    }

    /// The base64 NTLM negotiate message.
    fn negotiate(&self) -> Result<String> {
        let message = Message::Negotiate(NegotiateMessage {
            flags: Flags::NEGOTIATE_UNICODE
                | Flags::REQUEST_TARGET
                | Flags::NEGOTIATE_NTLM
                | Flags::NEGOTIATE_WORKSTATION_SUPPLIED,
            supplied_domain: String::new(),
            supplied_workstation: self.workstation.clone(),
            os_version: Default::default(),
        });
        Ok(BASE64_STANDARD.encode(
            message
                .to_bytes()
                .map_err(|error| CoreError::Ews(format!("NTLM negotiate: {error}")))?,
        ))
    }

    /// The base64 NTLM authenticate message for the server's challenge.
    fn authenticate(&self, challenge_b64: &str) -> Result<String> {
        let challenge_bytes = BASE64_STANDARD
            .decode(challenge_b64)
            .map_err(|error| CoreError::Auth(format!("EWS sign-in: {error}")))?;
        let challenge = Message::try_from(challenge_bytes.as_slice())
            .map_err(|error| CoreError::Auth(format!("EWS sign-in: {error}")))?;
        let Message::Challenge(challenge) = challenge else {
            return Err(CoreError::Auth(format!(
                "EWS sign-in: unexpected NTLM message {challenge:?}"
            )));
        };
        let target_information: Vec<u8> = challenge
            .target_information
            .iter()
            .flat_map(|entry| entry.to_bytes())
            .collect();
        let response = ntlmclient::respond_challenge_ntlm_v2(
            challenge.challenge,
            &target_information,
            ntlmclient::get_ntlm_time(),
            &self.credentials,
        );
        let message = response.to_message(
            &self.credentials,
            &self.workstation,
            Flags::NEGOTIATE_UNICODE | Flags::NEGOTIATE_NTLM,
        );
        Ok(BASE64_STANDARD.encode(
            message
                .to_bytes()
                .map_err(|error| CoreError::Ews(format!("NTLM authenticate: {error}")))?,
        ))
    }

    /// Where a sign-in redirect leads, if it stays on the same server: the
    /// sign-in never goes to an unrelated one.
    fn redirect(&self, url: &url::Url, reply: &Reply) -> Result<url::Url> {
        let location = reply.header("location").ok_or_else(|| {
            CoreError::Auth("EWS sign-in redirect without a location".into())
        })?;
        let next = url.join(location).map_err(|error| {
            CoreError::Auth(format!("EWS sign-in redirect: {error}"))
        })?;
        let same_server = next.scheme() == url.scheme()
            && next.host_str() == url.host_str()
            && next.port_or_known_default() == url.port_or_known_default();
        if !same_server {
            return Err(CoreError::Auth(format!(
                "EWS sign-in redirected from {url} to {next}, another server"
            )));
        }
        Ok(next)
    }
}

/// One HTTP reply: status, headers kept as received, and the body.
#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The first header named `name`, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Every header named `name`, case-insensitively.
    fn headers<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn is_redirect(status: u16) -> bool {
    (300..400).contains(&status)
}

/// The NTLM challenge in one `WWW-Authenticate` value, such as
/// `NTLM TlRMTVNTUAAC...` or a list naming several schemes.
fn ntlm_challenge(header: &str) -> Option<&str> {
    let mut tokens = header.split_whitespace();
    while let Some(token) = tokens.next() {
        if token.eq_ignore_ascii_case("NTLM") {
            return tokens.next();
        }
    }
    None
}

/// The path and query of `url`, as a request line writes them.
fn path_and_query(url: &url::Url) -> String {
    match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    }
}

/// Splits a sign-in name into NTLM's domain and user parts.
fn split_login(username: &str) -> (String, String) {
    let username = username.trim();
    if let Some((domain, user)) = username.split_once('\\') {
        (domain.trim().to_owned(), user.trim().to_owned())
    } else if let Some((user, domain)) = username.split_once('@') {
        (domain.trim().to_owned(), user.trim().to_owned())
    } else {
        (String::new(), username.to_owned())
    }
}

/// One HTTP/1.1 connection, with a read buffer that keeps what a reply did
/// not use.
struct Connection<S> {
    stream: S,
    buffer: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    /// Writes one request and reads its reply.
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        host: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
    ) -> std::io::Result<Reply> {
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Flectar-Mail/{}\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n",
            env!("CARGO_PKG_VERSION")
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if body.is_some() || method == "POST" {
            head.push_str(&format!("Content-Length: {}\r\n", body.map_or(0, <[u8]>::len)));
        }
        head.push_str("\r\n");
        self.stream.write_all(head.as_bytes()).await?;
        if let Some(body) = body {
            self.stream.write_all(body).await?;
        }
        self.stream.flush().await?;
        self.read_reply().await
    }

    /// Reads one final reply, taking in any `100 Continue` first.
    async fn read_reply(&mut self) -> std::io::Result<Reply> {
        loop {
            let head = self.read_head().await?;
            let (status, headers) = parse_head(&head)?;
            if status == 100 {
                continue;
            }
            let body = self.read_body(status, &headers).await?;
            return Ok(Reply {
                status,
                headers,
                body,
            });
        }
    }

    /// Reads one reply head, up to the empty line.
    async fn read_head(&mut self) -> std::io::Result<Vec<u8>> {
        loop {
            if let Some(end) = find(&self.buffer, b"\r\n\r\n") {
                return Ok(self.buffer.drain(..end + 4).collect());
            }
            if self.buffer.len() > MAX_HEAD_BYTES {
                return Err(protocol("the reply head is too long"));
            }
            if self.fill().await? == 0 {
                return Err(protocol("the connection closed before a reply"));
            }
        }
    }

    /// Reads a reply's body, by the length the reply gives it.
    async fn read_body(
        &mut self,
        status: u16,
        headers: &[(String, String)],
    ) -> std::io::Result<Vec<u8>> {
        if status == 204 || status == 304 {
            return Ok(Vec::new());
        }
        let chunked = headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
        });
        if chunked {
            return self.read_chunked().await;
        }
        if let Some(length) = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        {
            if length > MAX_RESPONSE_BYTES {
                return Err(protocol("the reply is too large"));
            }
            return self.read_exact(length).await;
        }
        // A challenge carries nothing useful, and reading to the end of a
        // kept-alive connection would wait forever.
        if status == 401 || status == 407 {
            return Ok(Vec::new());
        }
        self.read_to_end().await
    }

    /// Reads a body sent in chunks (RFC 9112 section 7.1).
    async fn read_chunked(&mut self) -> std::io::Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let line = self.read_line().await?;
            let size = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size, 16)
                .map_err(|_| protocol("a chunk without a size"))?;
            if size == 0 {
                // Trailer fields end with an empty line.
                loop {
                    if self.read_line().await?.is_empty() {
                        return Ok(body);
                    }
                }
            }
            if body.len() + size > MAX_RESPONSE_BYTES {
                return Err(protocol("the reply is too large"));
            }
            body.extend_from_slice(&self.read_exact(size).await?);
            if self.read_exact(2).await? != b"\r\n" {
                return Err(protocol("a chunk without its end"));
            }
        }
    }

    /// Reads one CRLF-terminated line, without the CRLF.
    async fn read_line(&mut self) -> std::io::Result<String> {
        loop {
            if let Some(end) = find(&self.buffer, b"\r\n") {
                let line = self.buffer.drain(..end + 2).collect::<Vec<u8>>();
                return Ok(String::from_utf8_lossy(&line[..end]).into_owned());
            }
            if self.buffer.len() > MAX_HEAD_BYTES {
                return Err(protocol("a line is too long"));
            }
            if self.fill().await? == 0 {
                return Err(protocol("the connection closed in a line"));
            }
        }
    }

    /// Reads exactly `length` bytes.
    async fn read_exact(&mut self, length: usize) -> std::io::Result<Vec<u8>> {
        while self.buffer.len() < length {
            if self.fill().await? == 0 {
                return Err(protocol("the connection closed in a reply body"));
            }
        }
        Ok(self.buffer.drain(..length).collect())
    }

    /// Reads the rest of the connection.
    async fn read_to_end(&mut self) -> std::io::Result<Vec<u8>> {
        loop {
            if self.buffer.len() > MAX_RESPONSE_BYTES {
                return Err(protocol("the reply is too large"));
            }
            if self.fill().await? == 0 {
                return Ok(std::mem::take(&mut self.buffer));
            }
        }
    }

    /// Reads more bytes into the buffer; returns how many, 0 at the end.
    async fn fill(&mut self) -> std::io::Result<usize> {
        let mut chunk = [0u8; 8192];
        let read = self.stream.read(&mut chunk).await?;
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(read)
    }
}

/// The position of `needle` in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The status and headers of a reply head.
fn parse_head(head: &[u8]) -> std::io::Result<(u16, Vec<(String, String)>)> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(protocol("the reply is not HTTP/1.1"));
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| protocol("the reply has no status"))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        // Obsolete line folding continues the previous value (RFC 9112
        // section 5.2).
        if let Some(rest) = line.strip_prefix([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(rest.trim());
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Ok((status, headers))
}

fn protocol(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::net::{TcpListener, TcpStream};

    /// The base64 challenge of a server that offers NTLM.
    fn challenge() -> String {
        let message = Message::Challenge(ntlmclient::ChallengeMessage {
            target_name: "EXCHANGE".into(),
            flags: Flags::NEGOTIATE_UNICODE | Flags::NEGOTIATE_NTLM,
            challenge: [1, 2, 3, 4, 5, 6, 7, 8],
            context: (0, 0),
            target_information: vec![],
            os_version: Default::default(),
        });
        BASE64_STANDARD.encode(message.to_bytes().unwrap())
    }

    /// Reads one HTTP request, head and body, from a socket.
    async fn read_request(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
            if read == 0 {
                break;
            }
        }
        String::from_utf8_lossy(&request).to_string()
    }

    /// Serves `script` on one connection, one reply per request, and returns
    /// the port and the requests as they came.
    async fn serve(script: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in_server = Arc::clone(&seen);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for reply in script {
                let request = read_request(&mut socket).await;
                seen_in_server.lock().unwrap().push(request);
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            socket.shutdown().await.ok();
        });
        (port, seen)
    }

    fn unauthorized() -> String {
        format!(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: NTLM {}\r\nContent-Length: 0\r\n\r\n",
            challenge()
        )
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// The client of a local plain-HTTP server, which stands in for Exchange
    /// so the connection logic is exercised without TLS.
    fn client(port: u16) -> ExchangeHttp {
        ExchangeHttp::new(
            proxy::Owner::App,
            &format!("http://127.0.0.1:{port}/EWS/Exchange.asmx"),
            "DOMAIN\\user",
            "secret",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_sign_in_runs_on_the_connection_that_carries_the_request() {
        let (port, seen) = serve(vec![
            unauthorized(),
            ok("signed in"),
            ok("<Envelope>mail</Envelope>"),
        ])
        .await;
        let client = client(port);
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut connection = Connection::new(stream);
        let reply = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"<Envelope>mail</Envelope>");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /EWS/Exchange.asmx HTTP/1.1"));
        assert!(requests[0].contains("Authorization: NTLM "));
        assert!(requests[1].contains("Authorization: NTLM "));
        // The authenticate message differs from the negotiate one.
        let sent = |request: &str| {
            request
                .lines()
                .find(|line| line.starts_with("Authorization: NTLM "))
                .unwrap()
                .to_owned()
        };
        assert_ne!(sent(&requests[0]), sent(&requests[1]));
        assert!(requests[2].starts_with("POST /EWS/Exchange.asmx HTTP/1.1"));
        assert!(requests[2].contains("Content-Type: text/xml; charset=utf-8"));
        assert!(requests[2].ends_with("<Envelope/>"));
    }

    #[tokio::test]
    async fn a_challenged_request_signs_in_again_and_repeats_once() {
        let (port, seen) = serve(vec![
            unauthorized(),
            ok("signed in"),
            unauthorized(),
            unauthorized(),
            ok("signed in again"),
            ok("mail"),
        ])
        .await;
        let client = client(port);
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut connection = Connection::new(stream);
        let reply = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.body, b"mail");
        assert_eq!(seen.lock().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn a_chunked_reply_is_read_whole() {
        let (port, _) = serve(vec![
            unauthorized(),
            ok("signed in"),
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".into(),
        ])
        .await;
        let client = client(port);
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut connection = Connection::new(stream);
        let reply = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.body, b"hello world");
    }

    #[tokio::test]
    async fn a_sign_in_redirect_to_another_server_is_refused() {
        let (port, _) = serve(vec![
            "HTTP/1.1 302 Found\r\nLocation: https://elsewhere.example.com/owa\r\nContent-Length: 0\r\n\r\n".into(),
        ])
        .await;
        let client = client(port);
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut connection = Connection::new(stream);
        let error = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .expect_err("no sign-in off the server");
        assert!(matches!(error, CoreError::Auth(_)));
    }

    #[test]
    fn logins_split_into_domain_and_user() {
        assert_eq!(
            split_login("CROC\\abeliakov"),
            ("CROC".to_string(), "abeliakov".to_string())
        );
        assert_eq!(
            split_login("abeliakov@orionsoft.ru"),
            ("orionsoft.ru".to_string(), "abeliakov".to_string())
        );
        assert_eq!(
            split_login("abeliakov"),
            (String::new(), "abeliakov".to_string())
        );
    }
}
