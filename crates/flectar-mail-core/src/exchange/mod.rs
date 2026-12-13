//! Exchange Web Services (EWS) transport.
//!
//! EWS speaks SOAP over HTTPS ([MS-OXWSCORE]). Thunderbird's `ews` crate
//! provides the typed operations and their XML; [`http`] is the HTTP/1.1
//! connection that answers NTLM on every connection, and [`client`] the
//! request/response plumbing. The sync layer calls typed operations through
//! [`client::EwsClient`].
//!
//! [MS-OXWSCORE]: https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-oxwscore/

pub(crate) mod actions;
pub(crate) mod autodiscover;
pub(crate) mod calendar;
pub mod client;
pub(crate) mod folders;
pub(crate) mod http;
pub(crate) mod photos;
pub(crate) mod send;
