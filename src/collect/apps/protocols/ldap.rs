//! LDAP StartTLS (RFC 4511): one extended request, then one reply. The
//! reply's length is in its encoding, so the bytes after it stay on the
//! socket for the TLS handshake.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::CertificateDer;

use crate::http::{HostPort, handshake};

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const OCTET_STRING: u8 = 0x04;
const ENUMERATED: u8 = 0x0a;
/// `ExtendedResponse`, application tag 24, constructed.
const EXTENDED_RESPONSE: u8 = 0x78;

/// A reply bigger than this is refused before it is buffered.
const MAX_REPLY: usize = 8 << 10;

/// StartTLS extended request, message id 1. The name is the OID
/// `1.3.6.1.4.1.1466.20037` in dotted-decimal text.
const REQUEST: &[u8] = b"\x30\x1d\x02\x01\x01\x77\x18\x80\x161.3.6.1.4.1.1466.20037";

pub(crate) async fn certificate(target: &HostPort) -> io::Result<CertificateDer<'static>> {
    let tcp = TcpStream::connect((target.host.as_str(), target.port)).await?;
    let tcp = starttls(tcp).await?;
    handshake(tcp, &target.host).await
}

async fn starttls(mut tcp: TcpStream) -> io::Result<TcpStream> {
    tcp.write_all(REQUEST).await?;
    let body = read_message(&mut tcp).await?;
    agreed(&body)?;
    Ok(tcp)
}

/// One LDAP message: the `30` tag, its definite length, then exactly that
/// many content bytes.
async fn read_message(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut tag = [0];
    read_exact(stream, &mut tag).await?;
    if tag[0] != SEQUENCE {
        return Err(invalid("ldap: bad reply"));
    }
    let len = read_length(stream).await?;
    if len > MAX_REPLY {
        return Err(invalid("ldap: reply is too long"));
    }
    let mut body = vec![0; len];
    read_exact(stream, &mut body).await?;
    Ok(body)
}

async fn read_length(stream: &mut TcpStream) -> io::Result<usize> {
    let mut first = [0];
    read_exact(stream, &mut first).await?;
    if first[0] < 0x80 {
        return Ok(usize::from(first[0]));
    }
    // `0x80` is the indefinite form, which LDAP does not use.
    let n = usize::from(first[0] & 0x7f);
    if n == 0 || n > 4 {
        return Err(invalid("ldap: bad reply"));
    }
    let mut bytes = vec![0; n];
    read_exact(stream, &mut bytes).await?;
    let len = bytes
        .iter()
        .try_fold(0usize, |len, &byte| {
            len.checked_shl(8).map(|len| len | usize::from(byte))
        })
        .ok_or_else(|| invalid("ldap: bad reply"))?;
    Ok(len)
}

async fn read_exact(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<()> {
    stream.read_exact(buf).await.map(|_| ()).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            invalid("ldap: connection closed")
        } else {
            error
        }
    })
}

/// `Ok` when the extended response says success. Otherwise the server's
/// diagnostic text, or its result code when that text is missing.
fn agreed(body: &[u8]) -> io::Result<()> {
    let mut message = Reader(body);
    let (tag, _) = message.next().ok_or_else(|| invalid("ldap: bad reply"))?;
    if tag != INTEGER {
        return Err(invalid("ldap: bad reply"));
    }
    let (tag, content) = message.next().ok_or_else(|| invalid("ldap: bad reply"))?;
    if tag != EXTENDED_RESPONSE {
        return Err(invalid("ldap: bad reply"));
    }
    let mut response = Reader(content);
    let (tag, code) = response.next().ok_or_else(|| invalid("ldap: bad reply"))?;
    if tag != ENUMERATED || code.is_empty() {
        return Err(invalid("ldap: bad reply"));
    }
    let code = code
        .iter()
        .try_fold(0u32, |code, &byte| {
            code.checked_shl(8).map(|code| code | u32::from(byte))
        })
        .ok_or_else(|| invalid("ldap: bad reply"))?;
    if code == 0 {
        return Ok(());
    }
    Err(refused(code, &mut response))
}

fn refused(code: u32, response: &mut Reader<'_>) -> io::Error {
    let text = response
        .next()
        .filter(|&(tag, _)| tag == OCTET_STRING)
        .and_then(|_| response.next())
        .filter(|&(tag, _)| tag == OCTET_STRING)
        .map(|(_, text)| text);
    match text.and_then(|text| std::str::from_utf8(text).ok()) {
        Some(text) if !text.is_empty() => invalid(format!("ldap: {text}")),
        _ => invalid(format!("ldap: result {code}")),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn next(&mut self) -> Option<(u8, &'a [u8])> {
        let (&tag, rest) = self.0.split_first()?;
        let (&first, rest) = rest.split_first()?;
        let (len, rest) = if first < 0x80 {
            (usize::from(first), rest)
        } else {
            let n = usize::from(first & 0x7f);
            if n == 0 || n > 4 || rest.len() < n {
                return None;
            }
            let len = rest[..n].iter().try_fold(0usize, |len, &byte| {
                len.checked_shl(8).map(|len| len | usize::from(byte))
            })?;
            (len, &rest[n..])
        };
        if rest.len() < len {
            return None;
        }
        let (content, rest) = rest.split_at(len);
        self.0 = rest;
        Some((tag, content))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn request_carries_the_starttls_oid() {
        let oid = b"1.3.6.1.4.1.1466.20037";
        assert_eq!(REQUEST.len(), 31);
        assert!(REQUEST.ends_with(oid));
        assert_eq!(REQUEST[8], u8::try_from(oid.len()).unwrap());
    }

    #[test]
    fn a_refusal_uses_the_server_text() {
        // message id 1, result 52, empty name, diagnostic "no".
        let body = b"\x02\x01\x01\x78\x09\x0a\x01\x34\x04\x00\x04\x02no";
        let error = agreed(body).unwrap_err();
        assert_eq!(error.to_string(), "ldap: no");

        let body = b"\x02\x01\x01\x78\x07\x0a\x01\x34\x04\x00\x04\x00";
        let error = agreed(body).unwrap_err();
        assert_eq!(error.to_string(), "ldap: result 52");
    }

    #[tokio::test]
    async fn leaves_bytes_after_starttls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = vec![0; REQUEST.len()];
            sock.read_exact(&mut request).await.unwrap();
            // Success, result code 0, then bytes that belong to TLS.
            sock.write_all(b"\x30\x0c\x02\x01\x01\x78\x07\x0a\x01\x00\x04\x00\x04\x00EXTRA")
                .await
                .unwrap();
            request
        });

        let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut client = starttls(client).await.unwrap();
        let mut extra = [0; 5];
        client.read_exact(&mut extra).await.unwrap();

        assert_eq!(&extra, b"EXTRA");
        assert_eq!(server.await.unwrap(), REQUEST);
    }
}
