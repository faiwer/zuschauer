//! SMTP STARTTLS (RFC 3207): read the greeting, `EHLO`, then `STARTTLS`.
//! The bytes after the final `220` belong to the TLS handshake, so replies
//! are read one byte at a time.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::CertificateDer;

use crate::http::{HostPort, handshake};

const MAX_LINE: usize = 1024;
const MAX_REPLY_LINES: usize = 48;

pub(crate) async fn certificate(target: &HostPort) -> io::Result<CertificateDer<'static>> {
    let tcp = TcpStream::connect((target.host.as_str(), target.port)).await?;
    let tcp = starttls(tcp).await?;
    handshake(tcp, &target.host).await
}

async fn starttls(mut tcp: TcpStream) -> io::Result<TcpStream> {
    reply(&mut tcp, 220).await?;
    tcp.write_all(b"EHLO localhost\r\n").await?;
    reply(&mut tcp, 250).await?;
    tcp.write_all(b"STARTTLS\r\n").await?;
    reply(&mut tcp, 220).await?;
    Ok(tcp)
}

/// Reads one SMTP reply and checks its final code. Continuations are lines
/// whose fourth character is `-`.
async fn reply(stream: &mut TcpStream, expect: u16) -> io::Result<()> {
    let mut count = 0;
    loop {
        count += 1;
        if count > MAX_REPLY_LINES {
            return Err(invalid("smtp: reply is too long"));
        }
        let line = read_line(stream).await?;
        if line.as_bytes().get(3) == Some(&b'-') {
            continue;
        }
        let code = line
            .get(..3)
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| invalid("smtp: bad reply"))?;
        if code != expect {
            return Err(invalid(format!("smtp: {line}")));
        }
        return Ok(());
    }
}

/// One line, without the trailing `\r\n`. Stops at `\n`, so bytes after the
/// line stay on the socket.
async fn read_line(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf = Vec::new();
    loop {
        let mut byte = [0];
        stream.read_exact(&mut byte).await.map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                invalid("smtp: connection closed")
            } else {
                error
            }
        })?;
        if byte[0] == b'\n' {
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return String::from_utf8(buf).map_err(|_| invalid("smtp: bad reply"));
        }
        if buf.len() == MAX_LINE {
            return Err(invalid("smtp: reply line is too long"));
        }
        buf.push(byte[0]);
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn leaves_bytes_after_starttls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(b"220-hi\r\n220 there\r\n").await.unwrap();
            let ehlo = read_line(&mut sock).await.unwrap();
            sock.write_all(b"250-smtp\r\n250 ok\r\n").await.unwrap();
            let starttls = read_line(&mut sock).await.unwrap();
            sock.write_all(b"220 go\r\nEXTRA").await.unwrap();
            (ehlo, starttls)
        });

        let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut client = starttls(client).await.unwrap();
        let mut extra = [0; 5];
        client.read_exact(&mut extra).await.unwrap();

        assert_eq!(&extra, b"EXTRA");
        let (ehlo, starttls) = server.await.unwrap();
        assert_eq!(ehlo, "EHLO localhost");
        assert_eq!(starttls, "STARTTLS");
    }
}
