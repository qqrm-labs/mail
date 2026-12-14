//! EWS operations over the Exchange HTTP connection.

use super::http::ExchangeHttp;
use crate::error::{CoreError, EwsError, Result};
use crate::net::proxy;
use ews::server_version::ExchangeServerVersion;
use ews::soap::{Envelope, Header};
use ews::{Operation, OperationResponse, ResponseClass};

/// A signed-in EWS session.
///
/// The sign-in runs on each connection that carries a request (NTLM
/// authenticates a connection, not a session), and a request the server
/// challenges again is repeated after a new handshake; see
/// [`ExchangeHttp`].
pub struct EwsClient {
    http: ExchangeHttp,
}

impl EwsClient {
    /// Signs in to the EWS endpoint at `url` with a domain account.
    ///
    /// `username` may be `DOMAIN\user`, `user@domain`, or a bare user name.
    /// `owner` picks the proxy and certificate settings of the connection.
    pub async fn connect(
        owner: proxy::Owner,
        url: &str,
        username: &str,
        password: &str,
        certificate_pem: &str,
    ) -> Result<Self> {
        let http = ExchangeHttp::new(owner, url, username, password, certificate_pem)?;
        Ok(Self { http })
    }

    /// The endpoint this session talks to.
    pub fn url(&self) -> &str {
        self.http.url()
    }

    /// Runs one typed EWS operation and returns its typed response message.
    ///
    /// A `ResponseClass::Error` or `Warning` in the response messages is an
    /// error here; callers that need every message use [`Self::call_raw`].
    pub async fn call<Op>(
        &self,
        operation: Op,
    ) -> Result<<Op::Response as OperationResponse>::Message>
    where
        Op: Operation,
    {
        let response = self.call_raw(operation).await?;
        let mut messages = response.into_response_messages();
        match messages.pop() {
            Some(ResponseClass::Success(message)) => Ok(message),
            Some(ResponseClass::Error(error)) => Err(CoreError::Ews(EwsError {
                operation: <Op as Operation>::NAME,
                code: Some(error.response_code),
                http_status: None,
                message: error.message_text,
            })),
            Some(ResponseClass::Warning(_)) => Err(CoreError::ews(format!(
                "{}: the server answered with a warning",
                <Op as Operation>::NAME
            ))),
            None => Err(CoreError::ews(format!(
                "{}: the server answered without a response message",
                <Op as Operation>::NAME
            ))),
        }
    }

    /// Runs one typed EWS operation and returns the whole response body,
    /// leaving the response messages for the caller to inspect.
    pub async fn call_raw<Op>(&self, operation: Op) -> Result<Op::Response>
    where
        Op: Operation,
    {
        let envelope = Envelope {
            headers: vec![Header::RequestServerVersion {
                version: ExchangeServerVersion::Exchange2013,
            }],
            body: operation,
        };
        let xml = envelope
            .as_xml_document()
            .map_err(|error| CoreError::ews(format!("{}: {error}", <Op as Operation>::NAME)))?;
        let reply = self.http.post(&xml).await?;
        let status = reply.status;
        let bytes = reply.body;
        if status == 401 {
            return Err(CoreError::Auth(format!(
                "EWS {}: the server asked to sign in again",
                <Op as Operation>::NAME
            )));
        }
        if !(200..300).contains(&status) {
            // Exchange reports a request it cannot take as a SOAP fault,
            // often with an HTTP error status.
            let fault = Envelope::<Op::Response>::from_xml_document(&bytes)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default();
            return Err(CoreError::Ews(EwsError {
                operation: <Op as Operation>::NAME,
                code: None,
                http_status: Some(status),
                message: if fault.is_empty() {
                    "the server refused the request".to_string()
                } else {
                    fault
                },
            }));
        }
        let envelope = Envelope::<Op::Response>::from_xml_document(&bytes)
            .map_err(|error| CoreError::ews(format!("EWS {}: {error}", <Op as Operation>::NAME)))?;
        Ok(envelope.body)
    }
}

/// The EWS endpoint for an account whose server is `host`: a bare host gets
/// the standard path, while a full URL keeps the path it names (Autodiscover
/// returns the whole endpoint, in any case or with a query).
pub fn ews_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.starts_with("http://") || host.starts_with("https://") {
        let Ok(mut url) = url::Url::parse(host) else {
            return host.to_owned();
        };
        if url.path().is_empty() || url.path() == "/" {
            url.set_path("/EWS/Exchange.asmx");
        }
        return url.to_string();
    }
    format!("https://{host}/EWS/Exchange.asmx")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ews_url_uses_the_standard_endpoint() {
        assert_eq!(
            ews_url("owa.croc.ru"),
            "https://owa.croc.ru/EWS/Exchange.asmx"
        );
        assert_eq!(
            ews_url("https://owa.croc.ru/EWS/Exchange.asmx"),
            "https://owa.croc.ru/EWS/Exchange.asmx"
        );
        assert_eq!(
            ews_url("https://exchange.example.com/"),
            "https://exchange.example.com/EWS/Exchange.asmx"
        );
        // A full endpoint from Autodiscover is kept as it is, whatever its
        // case or query.
        assert_eq!(
            ews_url("https://owa.croc.ru/ews/exchange.asmx"),
            "https://owa.croc.ru/ews/exchange.asmx"
        );
        assert_eq!(
            ews_url("https://owa.croc.ru/EWS/Exchange.asmx?x=1"),
            "https://owa.croc.ru/EWS/Exchange.asmx?x=1"
        );
    }
}
