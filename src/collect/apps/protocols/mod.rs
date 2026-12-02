//! STARTTLS preludes. Each one talks its plaintext protocol, then the socket
//! is ready for the TLS handshake.
//!
//! - `ldap`: StartTLS extended operation
//! - `smtp`: greeting, EHLO, STARTTLS

pub(super) mod ldap;
pub(super) mod smtp;
