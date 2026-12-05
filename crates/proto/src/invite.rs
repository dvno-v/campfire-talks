//! `campfire://HOST:PORT/CODE#FINGERPRINT` links.
//!
//! The link carries everything needed to join: where the server is, the
//! one-time invite code, and the certificate fingerprint that proves the
//! client reached the right server.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::Fingerprint;

const SCHEME: &str = "campfire://";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAddress {
    /// `host:port`, with IPv6 hosts in brackets: `[2001:db8::1]:7443`.
    pub authority: String,
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteLink {
    pub server: ServerAddress,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("link must start with {SCHEME}")]
    Scheme,
    #[error("link is missing the server fingerprint")]
    MissingFingerprint,
    #[error("server fingerprint is not valid")]
    Fingerprint,
    #[error("server address must be host:port")]
    Authority,
    #[error("invite code is missing or malformed")]
    Code,
}

pub fn encode_fingerprint(fingerprint: &Fingerprint) -> String {
    URL_SAFE_NO_PAD.encode(fingerprint)
}

pub fn decode_fingerprint(raw: &str) -> Result<Fingerprint, ParseError> {
    URL_SAFE_NO_PAD
        .decode(raw)
        .ok()
        .and_then(|bytes| Fingerprint::try_from(bytes).ok())
        .ok_or(ParseError::Fingerprint)
}

fn valid_authority(authority: &str) -> bool {
    let Some((host, port)) = authority.rsplit_once(':') else {
        return false;
    };
    let host_ok = if let Some(inner) = host.strip_prefix('[') {
        inner
            .strip_suffix(']')
            .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    };
    host_ok && port.parse::<u16>().is_ok_and(|port| port != 0)
}

fn valid_code(code: &str) -> bool {
    (8..=64).contains(&code.len())
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl ServerAddress {
    pub fn new(authority: impl Into<String>, fingerprint: Fingerprint) -> Result<Self, ParseError> {
        let authority = authority.into();
        if !valid_authority(&authority) {
            return Err(ParseError::Authority);
        }
        Ok(Self {
            authority,
            fingerprint,
        })
    }
}

impl fmt::Display for InviteLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{SCHEME}{}/{}#{}",
            self.server.authority,
            self.code,
            encode_fingerprint(&self.server.fingerprint)
        )
    }
}

impl FromStr for InviteLink {
    type Err = ParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let rest = raw.trim().strip_prefix(SCHEME).ok_or(ParseError::Scheme)?;
        let (rest, fingerprint) = rest.split_once('#').ok_or(ParseError::MissingFingerprint)?;
        let fingerprint = decode_fingerprint(fingerprint)?;
        let (authority, code) = rest.split_once('/').ok_or(ParseError::Code)?;
        if !valid_code(code) {
            return Err(ParseError::Code);
        }
        Ok(Self {
            server: ServerAddress::new(authority, fingerprint)?,
            code: code.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(authority: &str) -> InviteLink {
        InviteLink {
            server: ServerAddress::new(authority, [7; 32]).unwrap(),
            code: "AbCdEf123_-x".into(),
        }
    }

    #[test]
    fn round_trips() {
        for authority in ["127.0.0.1:7443", "[2001:db8::1]:7443", "chat.example.net:1"] {
            let original = link(authority);
            assert_eq!(
                original.to_string().parse::<InviteLink>().unwrap(),
                original
            );
        }
    }

    #[test]
    fn rejects_malformed_links() {
        let fp = encode_fingerprint(&[7; 32]);
        let cases = [
            (format!("https://h:1/AbCdEf12#{fp}"), ParseError::Scheme),
            (
                "campfire://h:1/AbCdEf12".into(),
                ParseError::MissingFingerprint,
            ),
            (
                "campfire://h:1/AbCdEf12#short".into(),
                ParseError::Fingerprint,
            ),
            (format!("campfire://h/AbCdEf12#{fp}"), ParseError::Authority),
            (
                format!("campfire://h:0/AbCdEf12#{fp}"),
                ParseError::Authority,
            ),
            (
                format!("campfire://[nope]:1/AbCdEf12#{fp}"),
                ParseError::Authority,
            ),
            (format!("campfire://h:1/short#{fp}"), ParseError::Code),
            (format!("campfire://h:1/has/slash1#{fp}"), ParseError::Code),
        ];
        for (raw, expected) in cases {
            assert_eq!(raw.parse::<InviteLink>().unwrap_err(), expected, "{raw}");
        }
    }
}
