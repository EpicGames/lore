// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `address:port` a server is reached at by its peers, parsed from configuration.

use std::fmt::Display;
use std::fmt::Formatter;
use std::net::IpAddr;
use std::net::Ipv6Addr;
use std::str::FromStr;

/// A server's own internal address and port, which a topology leaves out of its peer list.
///
/// Written as `address:port`: an IPv4 address, an IPv6 address in brackets
/// (`[fd00::1]:41340`) or a host name (`lore-0.lore-headless:41340`), and a port from 1 to
/// 65535.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelfAddress {
    host: String,
    /// `host` as an IP address, when it is one.
    ip: Option<IpAddr>,
    port: u16,
}

/// Why a value is not a valid [`SelfAddress`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelfAddressError {
    /// The value has no `:port` after the address.
    MissingPort,
    /// The port is not a number from 1 to 65535.
    InvalidPort,
    /// The value is an IPv6 address without brackets.
    UnbracketedIpv6,
    /// The address is empty, or is neither an IP address nor a host name.
    InvalidAddress,
}

impl SelfAddress {
    /// Whether a peer at `address` and `port` is this address. Host names compare without
    /// regard to case, and IP addresses compare by value, so `fd00:0::1` matches `fd00::1`.
    pub fn matches(&self, address: &str, port: u16) -> bool {
        if port != self.port {
            return false;
        }
        if address.eq_ignore_ascii_case(&self.host) {
            return true;
        }
        let Some(ip) = self.ip else {
            return false;
        };
        let address = address
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(address);
        address.parse::<IpAddr>() == Ok(ip)
    }
}

impl FromStr for SelfAddress {
    type Err = SelfAddressError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (host, port) = if let Some(bracketed) = value.strip_prefix('[') {
            let (inner, rest) = bracketed
                .split_once(']')
                .ok_or(SelfAddressError::InvalidAddress)?;
            if inner.parse::<Ipv6Addr>().is_err() {
                return Err(SelfAddressError::InvalidAddress);
            }
            if rest.is_empty() {
                return Err(SelfAddressError::MissingPort);
            }
            let port = rest
                .strip_prefix(':')
                .ok_or(SelfAddressError::InvalidAddress)?;
            (inner, port)
        } else {
            let (host, port) = value
                .rsplit_once(':')
                .ok_or(SelfAddressError::MissingPort)?;
            if host.contains(':') {
                return Err(SelfAddressError::UnbracketedIpv6);
            }
            if !is_host_name_or_ipv4(host) {
                return Err(SelfAddressError::InvalidAddress);
            }
            (host, port)
        };

        // `u16::from_str` accepts a leading `+`, which an address:port never has.
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(SelfAddressError::InvalidPort);
        }
        let port = match port.parse::<u16>() {
            Ok(0) | Err(_) => return Err(SelfAddressError::InvalidPort),
            Ok(port) => port,
        };

        Ok(SelfAddress {
            host: host.to_string(),
            ip: host.parse().ok(),
            port,
        })
    }
}

/// Whether `host` is non-empty and made only of the characters of a host name or an IPv4
/// address.
fn is_host_name_or_ipv4(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

impl Display for SelfAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

impl Display for SelfAddressError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            SelfAddressError::MissingPort => "expected address:port, but no port is given",
            SelfAddressError::InvalidPort => "the port must be a number from 1 to 65535",
            SelfAddressError::UnbracketedIpv6 => {
                "an IPv6 address must be written in brackets, as in [fd00::1]:41340"
            }
            SelfAddressError::InvalidAddress => {
                "the address must be an IPv4 address, an IPv6 address in brackets or a host name"
            }
        };
        f.write_str(message)
    }
}

impl std::error::Error for SelfAddressError {}
