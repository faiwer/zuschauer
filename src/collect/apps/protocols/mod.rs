//! STARTTLS preludes. Each one talks its plaintext protocol, then the socket
//! is ready for the TLS handshake.
//!
//! - `smtp`: greeting, EHLO, STARTTLS

pub(super) mod smtp;
