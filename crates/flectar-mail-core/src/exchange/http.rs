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

/// A connection stream: TLS in the app, a plain socket in the tests.
trait IoStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> IoStream for T {}
type BoxedStream = Box<dyn IoStream>;

/// An EWS endpoint and the account sign-in used on it.
pub struct ExchangeHttp {
    owner: proxy::Owner,
    url: url::Url,
    host: String,
    port: u16,
    host_header: String,
    credentials: Credentials,
    workstation: String,
    /// The TLS trust of the account, built once: with imported certificates
    /// it parses them, which is not done per request.
    connector: tokio_rustls::TlsConnector,
    /// The signed-in connection kept for the next request, if any. NTLM
    /// authenticates a connection, so one that answered is reused instead of
    /// paying for the handshake again.
    connection: tokio::sync::Mutex<Option<Connection<BoxedStream>>>,
}

impl ExchangeHttp {
    /// The client of `url`, signing in as `username` (`DOMAIN\user`,
    /// `user@domain`, or a bare user name). `owner` picks the proxy, and
    /// `certificate_pem` the certificates imported for the account.
    pub fn new(
        owner: proxy::Owner,
        url: &str,
        username: &str,
        password: &str,
        certificate_pem: &str,
    ) -> Result<Self> {
        let url = url::Url::parse(url.trim())
            .map_err(|error| CoreError::Network(format!("EWS endpoint: {error}")))?;
        // The sign-in travels in a header, so a cleartext endpoint would
        // expose it to the network.
        if url.scheme() != "https" {
            return Err(CoreError::Network(format!(
                "EWS needs an https endpoint, not {}",
                url.scheme()
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CoreError::Network(
                "EWS endpoint must not carry a user name or password".into(),
            ));
        }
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
            connector: tls::connector(certificate_pem)?,
            connection: Default::default(),
        })
    }

    /// The endpoint this client talks to.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// Posts one EWS request, signing in on its connection first.
    ///
    /// A connection that already answered is reused. One that failed or was
    /// closed is dropped, and nothing already written is sent again: a lost
    /// answer stays a lost answer for the caller to classify.
    pub async fn post(&self, body: &[u8]) -> Result<Reply> {
        let request = async {
            // The lock is only held to take the connection and to put it
            // back: a slow server must not block another request.
            let kept = {
                let mut guard = self.connection.lock().await;
                guard.take()
            };
            let mut connection = match kept {
                Some(connection) => connection,
                None => self.open().await?,
            };
            let reply = self.post_on(&mut connection, body).await?;
            if !reply.closes_connection() {
                *self.connection.lock().await = Some(connection);
            }
            Ok(reply)
        };
        tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| CoreError::Network("EWS request timed out".into()))?
    }

    /// Posts one EWS request on an open connection, answering the NTLM
    /// challenge on that connection.
    ///
    /// A connection that is signed in already sends the request as it is,
    /// and answers a new challenge directly. Otherwise the negotiate message
    /// goes with the request itself, not with a probe: an EWS endpoint may
    /// answer another method with 405 before it asks for a sign-in. The
    /// authenticated request carries the same body, and only its reply
    /// decides whether the sign-in worked, because it is the request the
    /// server answers after accepting it.
    async fn post_on<S>(&self, connection: &mut Connection<S>, body: &[u8]) -> Result<Reply>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut url = self.url.clone();
        let mut challenge = None;
        if connection.authenticated {
            let path = path_and_query(&url);
            let reply = self.send(connection, &path, None, body).await?;
            if reply.status != 401 {
                return Ok(reply);
            }
            // The server wants the sign-in again on this connection.
            connection.authenticated = false;
            challenge = reply
                .headers("www-authenticate")
                .find_map(ntlm_challenge)
                .map(str::to_owned);
        }
        let challenge = match challenge {
            Some(challenge) => challenge,
            None => {
                let mut redirects = 0;
                let reply = loop {
                    let path = path_and_query(&url);
                    let reply = self
                        .send(connection, &path, Some(&self.negotiate_token()?), body)
                        .await?;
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
                if reply.status != 401 {
                    // Answered without a sign-in, or refused for another reason.
                    return Ok(reply);
                }
                reply
                    .headers("www-authenticate")
                    .find_map(ntlm_challenge)
                    .ok_or_else(|| {
                        CoreError::Auth(format!(
                            "EWS sign-in at {url} did not offer NTLM (HTTP 401)"
                        ))
                    })?
                    .to_owned()
            }
        };
        let path = path_and_query(&url);
        let authenticate = self.authenticate(&challenge)?;
        let reply = self
            .send(connection, &path, Some(&authenticate), body)
            .await?;
        if reply.status == 401 {
            return Err(CoreError::Auth("EWS sign-in was refused (HTTP 401)".into()));
        }
        connection.authenticated = true;
        Ok(reply)
    }

    /// Sends one POST, with an NTLM message when given.
    async fn send<S>(
        &self,
        connection: &mut Connection<S>,
        path: &str,
        ntlm: Option<&str>,
        body: &[u8],
    ) -> Result<Reply>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut headers = vec![("Content-Type", "text/xml; charset=utf-8".to_string())];
        if let Some(ntlm) = ntlm {
            headers.push(("Authorization", format!("NTLM {ntlm}")));
        }
        connection
            .request("POST", path, &self.host_header, &headers, Some(body))
            .await
            .map_err(|error| match error {
                ReplyError::TooLarge => CoreError::ResponseTooLarge {
                    context: "EWS response",
                    max_bytes: MAX_RESPONSE_BYTES,
                },
                ReplyError::Io(error) => CoreError::Network(format!("EWS request: {error}")),
            })
    }

    /// A connection to the endpoint, through the account's proxy.
    async fn open(&self) -> Result<Connection<BoxedStream>> {
        // HTTP proxy semantics: an HTTP proxy gets a CONNECT tunnel here,
        // as it does for the app's other HTTP clients.
        let tcp = proxy::connect_http(self.owner, "https", &self.host, self.port)
            .await
            .map_err(|error| CoreError::Network(format!("EWS connection: {error}")))?;
        // rustls wants the bare name or address, not the Host header's
        // bracketed IPv6 form.
        let tls_host = self.host.trim_start_matches('[').trim_end_matches(']');
        let stream = tls::handshake(&self.connector, tcp, tls_host)
            .await
            .map_err(|error| {
                CoreError::Tls(format!(
                    "EWS TLS: {error}. {}",
                    tls::handshake_advice(&error)
                ))
            })?;
        Ok(Connection::new(Box::new(stream)))
    }

    /// The base64 NTLM negotiate message.
    fn negotiate_token(&self) -> Result<String> {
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
                .map_err(|error| CoreError::ews(format!("NTLM negotiate: {error}")))?,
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
                .map_err(|error| CoreError::ews(format!("NTLM authenticate: {error}")))?,
        ))
    }

    /// Where a sign-in redirect leads, if it stays on the same server: the
    /// sign-in never goes to an unrelated one.
    fn redirect(&self, url: &url::Url, reply: &Reply) -> Result<url::Url> {
        let location = reply
            .header("location")
            .ok_or_else(|| CoreError::Auth("EWS sign-in redirect without a location".into()))?;
        let next = url
            .join(location)
            .map_err(|error| CoreError::Auth(format!("EWS sign-in redirect: {error}")))?;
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
    /// Whether the connection cannot carry another request.
    closes: bool,
}

impl Reply {
    /// The first header named `name`, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Whether the server ends this connection after the reply.
    pub fn closes_connection(&self) -> bool {
        self.closes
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
    // 303 asks for a GET of the location, and this client only has a POST to
    // send; 304 and the unused 305/306 are not redirects.
    matches!(status, 301 | 302 | 307 | 308)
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
    /// Whether the NTLM exchange on this connection succeeded.
    authenticated: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
            authenticated: false,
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
    ) -> std::result::Result<Reply, ReplyError> {
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {}\r\nAccept-Encoding: identity\r\nConnection: keep-alive\r\n",
            proxy::USER_AGENT
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if body.is_some() || method == "POST" {
            head.push_str(&format!(
                "Content-Length: {}\r\n",
                body.map_or(0, <[u8]>::len)
            ));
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
    async fn read_reply(&mut self) -> std::result::Result<Reply, ReplyError> {
        loop {
            let head = self.read_head().await?;
            let (status, headers) = parse_head(&head)?;
            // Every 1xx is interim: the final reply follows it.
            if (100..200).contains(&status) {
                continue;
            }
            // RFC 9112 section 9.3: HTTP/1.0 closes unless it says
            // keep-alive, and a body delimited by the connection's end does.
            let http_10 = head.starts_with(b"HTTP/1.0");
            let connection: Vec<String> = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
                .flat_map(|(_, value)| value.split(','))
                .map(|token| token.trim().to_ascii_lowercase())
                .collect();
            let mut closes = connection.iter().any(|token| token == "close")
                || (http_10 && !connection.iter().any(|token| token == "keep-alive"));
            let (body, close_delimited) = self.read_body(status, &headers).await?;
            closes |= close_delimited;
            return Ok(Reply {
                status,
                headers,
                body,
                closes,
            });
        }
    }

    /// Reads one reply head, up to the empty line.
    async fn read_head(&mut self) -> std::result::Result<Vec<u8>, ReplyError> {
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

    /// Reads a reply's body, by the length the reply gives it. The flag says
    /// the body ended with the connection, which cannot be reused then.
    async fn read_body(
        &mut self,
        status: u16,
        headers: &[(String, String)],
    ) -> std::result::Result<(Vec<u8>, bool), ReplyError> {
        if status == 204 || status == 304 {
            return Ok((Vec::new(), false));
        }
        // The last transfer coding decides the framing (RFC 9112 section 6.3);
        // only chunked is something this client can read.
        let transfer_encoding: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
            .map(|(_, value)| value.as_str())
            .collect();
        if !transfer_encoding.is_empty() {
            let chunked = transfer_encoding
                .last()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("chunked"));
            if !chunked {
                return Err(protocol(
                    "the reply uses a transfer coding this client cannot read",
                ));
            }
            return Ok((self.read_chunked().await?, false));
        }
        let lengths: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.as_str())
            .collect();
        if let Some(first) = lengths.first() {
            // Conflicting lengths are a smuggling risk, not a detail
            // (RFC 9112 section 6.3).
            if lengths.iter().any(|length| length.trim() != first.trim()) {
                return Err(protocol("the reply gives conflicting lengths"));
            }
            let length = first
                .trim()
                .parse::<usize>()
                .map_err(|_| protocol("the reply gives an invalid length"))?;
            if length > MAX_RESPONSE_BYTES {
                return Err(ReplyError::TooLarge);
            }
            return Ok((self.read_exact(length).await?, false));
        }
        // The body runs to the end of the connection.
        Ok((self.read_to_end().await?, true))
    }

    /// Reads a body sent in chunks (RFC 9112 section 7.1).
    async fn read_chunked(&mut self) -> std::result::Result<Vec<u8>, ReplyError> {
        let mut body = Vec::new();
        loop {
            let line = self.read_line().await?;
            let size = line.split(';').next().unwrap_or("").trim();
            let size =
                usize::from_str_radix(size, 16).map_err(|_| protocol("a chunk without a size"))?;
            if size == 0 {
                // Trailer fields end with an empty line.
                loop {
                    if self.read_line().await?.is_empty() {
                        return Ok(body);
                    }
                }
            }
            // The size comes from the server: add it without overflowing.
            if size > MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
                return Err(ReplyError::TooLarge);
            }
            body.extend_from_slice(&self.read_exact(size).await?);
            if self.read_exact(2).await? != b"\r\n" {
                return Err(protocol("a chunk without its end"));
            }
        }
    }

    /// Reads one CRLF-terminated line, without the CRLF.
    async fn read_line(&mut self) -> std::result::Result<String, ReplyError> {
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
    async fn read_exact(&mut self, length: usize) -> std::result::Result<Vec<u8>, ReplyError> {
        while self.buffer.len() < length {
            if self.fill().await? == 0 {
                return Err(protocol("the connection closed in a reply body"));
            }
        }
        Ok(self.buffer.drain(..length).collect())
    }

    /// Reads the rest of the connection.
    async fn read_to_end(&mut self) -> std::result::Result<Vec<u8>, ReplyError> {
        loop {
            if self.buffer.len() > MAX_RESPONSE_BYTES {
                return Err(ReplyError::TooLarge);
            }
            if self.fill().await? == 0 {
                return Ok(std::mem::take(&mut self.buffer));
            }
        }
    }

    /// Reads more bytes into the buffer; returns how many, 0 at the end.
    async fn fill(&mut self) -> std::result::Result<usize, ReplyError> {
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
fn parse_head(head: &[u8]) -> std::result::Result<(u16, Vec<(String, String)>), ReplyError> {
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

/// Why one HTTP exchange failed: the connection, or a reply over the limit.
#[derive(Debug, thiserror::Error)]
enum ReplyError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the reply is too large")]
    TooLarge,
}

/// A malformed reply.
fn protocol(message: &str) -> ReplyError {
    ReplyError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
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

    fn ok_closing(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The client of a local server, which stands in for Exchange so the
    /// connection logic is exercised without TLS. The endpoint is https
    /// because a real one must be; the test connection is a plain socket.
    fn client(port: u16) -> ExchangeHttp {
        ExchangeHttp::new(
            proxy::Owner::App,
            &format!("https://127.0.0.1:{port}/EWS/Exchange.asmx"),
            "DOMAIN\\user",
            "secret",
            "",
        )
        .unwrap()
    }

    /// Opens the test connection the client's requests run on.
    async fn connection(port: u16) -> Connection<TcpStream> {
        Connection::new(TcpStream::connect(("127.0.0.1", port)).await.unwrap())
    }

    /// The NTLM authorization line of one request.
    fn sent(request: &str) -> String {
        request
            .lines()
            .find(|line| line.starts_with("Authorization: NTLM "))
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn the_sign_in_runs_on_the_connection_that_carries_the_request() {
        let (port, seen) = serve(vec![unauthorized(), ok("<Envelope>mail</Envelope>")]).await;
        let client = client(port);
        let reply = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"<Envelope>mail</Envelope>");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2);
        // The challenge is asked for with the request itself, on the
        // connection...
        assert!(requests[0].starts_with("POST /EWS/Exchange.asmx HTTP/1.1"));
        assert!(requests[0].contains("Authorization: NTLM "));
        // ...and answered on it, the body carried again.
        assert!(requests[1].starts_with("POST /EWS/Exchange.asmx HTTP/1.1"));
        assert!(requests[1].contains("Content-Type: text/xml; charset=utf-8"));
        assert!(requests[1].ends_with("<Envelope/>"));
        // The authenticate message differs from the negotiate one.
        assert_ne!(sent(&requests[0]), sent(&requests[1]));
    }

    #[tokio::test]
    async fn a_signed_in_connection_skips_the_handshake() {
        let (port, seen) = serve(vec![unauthorized(), ok("one"), ok("two")]).await;
        let client = client(port);
        let mut connection = connection(port).await;
        let first = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(first.body, b"one");
        let second = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(second.body, b"two");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains("Authorization: NTLM "));
        assert!(requests[1].contains("Authorization: NTLM "));
        // The signed-in connection sends the third request as it is.
        assert!(!requests[2].contains("Authorization:"), "{}", requests[2]);
        assert!(requests[2].ends_with("<Envelope/>"));
    }

    #[tokio::test]
    async fn a_closed_reply_is_not_kept() {
        let (port, _) = serve(vec![unauthorized(), ok_closing("done")]).await;
        let client = client(port);
        *client.connection.lock().await = Some(Connection::new(Box::new(
            TcpStream::connect(("127.0.0.1", port)).await.unwrap(),
        ) as BoxedStream));
        let reply = client.post(b"<Envelope/>").await.unwrap();
        assert_eq!(reply.body, b"done");
        assert!(
            client.connection.lock().await.is_none(),
            "a closed connection is dropped"
        );
    }

    #[tokio::test]
    async fn an_open_reply_keeps_the_connection() {
        let (port, seen) = serve(vec![unauthorized(), ok("one"), ok("two")]).await;
        let client = client(port);
        *client.connection.lock().await = Some(Connection::new(Box::new(
            TcpStream::connect(("127.0.0.1", port)).await.unwrap(),
        ) as BoxedStream));
        let reply = client.post(b"<Envelope/>").await.unwrap();
        assert_eq!(reply.body, b"one");
        assert!(
            client.connection.lock().await.is_some(),
            "the signed-in connection is kept"
        );
        // The second request goes over the kept connection, with no second
        // handshake.
        let reply = client.post(b"<Envelope/>").await.unwrap();
        assert_eq!(reply.body, b"two");
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(!requests[2].contains("Authorization:"), "{}", requests[2]);
    }

    #[tokio::test]
    async fn a_refused_sign_in_is_an_auth_error() {
        let (port, _) = serve(vec![
            unauthorized(),
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".into(),
        ])
        .await;
        let client = client(port);
        let error = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .expect_err("the sign-in was refused");
        assert!(matches!(error, CoreError::Auth(_)));
    }

    #[tokio::test]
    async fn a_server_that_offers_no_ntlm_is_an_auth_error() {
        let (port, _) = serve(vec![
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"exchange\"\r\nContent-Length: 0\r\n\r\n".into(),
        ])
        .await;
        let client = client(port);
        let error = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .expect_err("no NTLM offered");
        assert!(
            matches!(error, CoreError::Auth(message) if message.contains("did not offer NTLM"))
        );
    }

    #[tokio::test]
    async fn a_chunked_reply_is_read_whole() {
        let (port, _) = serve(vec![
            unauthorized(),
            // An interim reply comes before the final one, on the same
            // request.
            "HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n\
             HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
                .into(),
        ])
        .await;
        let client = client(port);
        let reply = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.body, b"hello world");
    }

    #[tokio::test]
    async fn a_reply_with_conflicting_lengths_is_refused() {
        // Two different lengths are a smuggling risk, not a detail.
        let (port, _) = serve(vec![
            unauthorized(),
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\nhello".into(),
        ])
        .await;
        let client = client(port);
        let error = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .expect_err("no length to trust");
        assert!(matches!(error, CoreError::Network(_)));
    }

    #[tokio::test]
    async fn a_204_leaves_the_connection_in_step() {
        // A reply without a body must not eat the next reply's head.
        let (port, _) = serve(vec![
            unauthorized(),
            "HTTP/1.1 204 No Content\r\n\r\n".into(),
            unauthorized(),
            ok("next"),
        ])
        .await;
        let client = client(port);
        let mut connection = connection(port).await;
        let first = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(first.status, 204);
        assert!(first.body.is_empty());
        let second = client
            .post_on(&mut connection, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(second.body, b"next");
    }

    #[tokio::test]
    async fn a_same_server_redirect_is_followed() {
        let (port, seen) = serve(vec![
            "HTTP/1.1 302 Found\r\nLocation: /owa/auth.owa\r\nContent-Length: 0\r\n\r\n".into(),
            unauthorized(),
            ok("mail"),
        ])
        .await;
        let client = client(port);
        let reply = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .unwrap();
        assert_eq!(reply.body, b"mail");
        let requests = seen.lock().unwrap();
        assert!(
            requests[1].starts_with("POST /owa/auth.owa HTTP/1.1"),
            "{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn an_oversized_reply_keeps_its_typed_error() {
        let (port, _) = serve(vec![
            unauthorized(),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_RESPONSE_BYTES + 1
            ),
        ])
        .await;
        let client = client(port);
        let error = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .expect_err("too large");
        assert!(
            matches!(error, CoreError::ResponseTooLarge { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_reply_with_a_broken_length_is_an_error() {
        let (port, _) = serve(vec![
            unauthorized(),
            "HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\nbody".into(),
        ])
        .await;
        let client = client(port);
        let error = client
            .post_on(&mut connection(port).await, b"<Envelope/>")
            .await
            .expect_err("no length to read");
        assert!(matches!(error, CoreError::Network(_)));
    }

    #[test]
    fn cleartext_and_userinfo_endpoints_are_refused() {
        // The sign-in travels in a header: only https may carry it.
        assert!(
            ExchangeHttp::new(
                proxy::Owner::App,
                "http://exchange.example.com/EWS/Exchange.asmx",
                "user",
                "secret",
                "",
            )
            .is_err()
        );
        assert!(
            ExchangeHttp::new(
                proxy::Owner::App,
                "https://user:secret@exchange.example.com/EWS/Exchange.asmx",
                "user",
                "secret",
                "",
            )
            .is_err()
        );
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
