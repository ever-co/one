//! The strict reading of a request head. The core judges a head that means one thing only (S2 section 2,
//! steps 1 and 2); one that two programs could read in two ways never reaches it. The parser of the HTTP
//! library has already refused what it cannot read (431 for a head above the limits, 400 for the rest);
//! here are the rules that it lets pass.

use ever_one_app_gateway_core::{FieldValue, Head, Peer};
use hyper::http::request::Parts;
use hyper::http::{Version, header};

/// Why a head was not read. It goes into the log, never to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Not HTTP/1.1 or HTTP/1.0.
    Version,
    /// The target is not a path: an absolute address, an authority (`CONNECT`) or `*`.
    Target,
    /// No `Host`, more than one, an empty one, or one that is no host.
    Host,
    /// More than one `Content-Length`.
    Lengths,
    /// `Transfer-Encoding` beside `Content-Length`, more than once, with another coding than `chunked`
    /// alone, or in HTTP/1.0, which has no such field (RFC 9112, section 6.1: its framing is faulty): the
    /// two programs on each side of the gateway could cut the body in two places.
    Coding,
}

/// The head for the core, or why there is none.
pub(crate) fn read(parts: &Parts, peer: Peer) -> Result<Head, Unread> {
    if !matches!(parts.version, Version::HTTP_11 | Version::HTTP_10) {
        return Err(Unread::Version);
    }
    let uri = &parts.uri;
    let path = uri.path();
    if uri.scheme().is_some() || uri.authority().is_some() || !path.starts_with('/') {
        return Err(Unread::Target);
    }
    let headers = &parts.headers;
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = match (hosts.next(), hosts.next()) {
        (Some(host), None) => host.to_str().map_err(|_| Unread::Host)?,
        _ => return Err(Unread::Host),
    };
    if host.is_empty() || !host.bytes().all(host_byte) {
        return Err(Unread::Host);
    }
    let lengths = headers.get_all(header::CONTENT_LENGTH).iter().count();
    if lengths > 1 {
        return Err(Unread::Lengths);
    }
    let mut codings = headers.get_all(header::TRANSFER_ENCODING).iter();
    let old = parts.version == Version::HTTP_10;
    match (codings.next(), codings.next()) {
        (None, _) => {}
        (Some(coding), None)
            if !old && lengths == 0 && coding.as_bytes().eq_ignore_ascii_case(b"chunked") => {}
        _ => return Err(Unread::Coding),
    }
    let fields = headers
        .iter()
        .filter(|(name, _)| *name != header::HOST)
        .map(|(name, value)| {
            let value = FieldValue(value.as_bytes().to_vec());
            (name.as_str().to_owned(), value)
        })
        .collect();
    Ok(Head {
        method: parts.method.as_str().to_owned(),
        host: host.to_owned(),
        path: path.to_owned(),
        query: uri.query().map(str::to_owned),
        fields,
        peer,
    })
}

/// What a host, with its port, may hold: a name, an IPv4 address or an IPv6 one in brackets. A user name,
/// a space or a slash are no part of it.
const fn host_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Request;

    fn head(request: Request<()>) -> Result<Head, Unread> {
        let (parts, ()) = request.into_parts();
        read(&parts, Peer::LocalSocket)
    }

    fn get(target: &str) -> hyper::http::request::Builder {
        Request::get(target).header("Host", "notes.example.com")
    }

    #[test]
    fn a_plain_head_is_read_as_it_was_sent() {
        let request = get("/a/b?c=d").header("Accept", "text/html").body(());
        let read = head(request.unwrap()).unwrap();
        assert_eq!(
            (read.method.as_str(), read.host.as_str(), read.path.as_str()),
            ("GET", "notes.example.com", "/a/b")
        );
        assert_eq!(read.query.as_deref(), Some("c=d"));
        assert_eq!(read.fields.len(), 1, "Host is not among the fields");
    }

    #[test]
    fn a_head_that_two_programs_read_in_two_ways_is_refused() {
        let two_hosts = get("/").header("Host", "wiki.example.com").body(());
        assert_eq!(head(two_hosts.unwrap()).unwrap_err(), Unread::Host);
        let no_host = Request::get("/").body(());
        assert_eq!(head(no_host.unwrap()).unwrap_err(), Unread::Host);
        let user = Request::get("/")
            .header("Host", "ada@notes.example.com")
            .body(());
        assert_eq!(head(user.unwrap()).unwrap_err(), Unread::Host);
        let absolute = get("http://wiki.example.com/").body(());
        assert_eq!(head(absolute.unwrap()).unwrap_err(), Unread::Target);
        let star = Request::options("*")
            .header("Host", "notes.example.com")
            .body(());
        assert_eq!(head(star.unwrap()).unwrap_err(), Unread::Target);
        let both = get("/")
            .header("Content-Length", "3")
            .header("Transfer-Encoding", "chunked")
            .body(());
        assert_eq!(head(both.unwrap()).unwrap_err(), Unread::Coding);
        let zipped = get("/")
            .header("Transfer-Encoding", "gzip, chunked")
            .body(());
        assert_eq!(head(zipped.unwrap()).unwrap_err(), Unread::Coding);
        let lengths = get("/")
            .header("Content-Length", "3")
            .header("Content-Length", "3")
            .body(());
        assert_eq!(head(lengths.unwrap()).unwrap_err(), Unread::Lengths);
        let coded_old = get("/")
            .version(Version::HTTP_10)
            .header("Transfer-Encoding", "chunked")
            .body(());
        assert_eq!(head(coded_old.unwrap()).unwrap_err(), Unread::Coding);
        let plain_old = get("/").version(Version::HTTP_10).body(());
        assert!(
            head(plain_old.unwrap()).is_ok(),
            "HTTP/1.0 without a coding is read"
        );
        let old = get("/").version(Version::HTTP_2).body(());
        assert_eq!(head(old.unwrap()).unwrap_err(), Unread::Version);
        let chunked = get("/").header("Transfer-Encoding", "Chunked").body(());
        assert!(head(chunked.unwrap()).is_ok());
    }
}
