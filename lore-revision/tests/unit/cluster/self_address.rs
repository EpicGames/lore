// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_revision::cluster::self_address::SelfAddress;
use lore_revision::cluster::self_address::SelfAddressError;

fn parse(value: &str) -> Result<SelfAddress, SelfAddressError> {
    value.parse()
}

#[test]
fn parses_ipv4_address_and_port() {
    let address = parse("10.0.0.5:41340").expect("valid");
    assert_eq!(address.to_string(), "10.0.0.5:41340");
}

#[test]
fn parses_bracketed_ipv6_address_and_port() {
    let address = parse("[fd00::1]:41340").expect("valid");
    assert!(address.matches("fd00::1", 41340));
    assert_eq!(address.to_string(), "[fd00::1]:41340");
}

#[test]
fn parses_host_name_and_port() {
    let address = parse("lore-0.lore-headless:41340").expect("valid");
    assert_eq!(address.to_string(), "lore-0.lore-headless:41340");
}

#[test]
fn parses_port_bounds() {
    assert!(parse("host:1").expect("valid").matches("host", 1));
    assert!(parse("host:65535").expect("valid").matches("host", 65535));
}

#[test]
fn rejects_missing_port() {
    assert_eq!(parse("10.0.0.5"), Err(SelfAddressError::MissingPort));
    assert_eq!(parse("lore-0.lore"), Err(SelfAddressError::MissingPort));
    assert_eq!(parse("[fd00::1]"), Err(SelfAddressError::MissingPort));
}

#[test]
fn rejects_invalid_port() {
    assert_eq!(parse("host:"), Err(SelfAddressError::InvalidPort));
    assert_eq!(parse("host:0"), Err(SelfAddressError::InvalidPort));
    assert_eq!(parse("host:65536"), Err(SelfAddressError::InvalidPort));
    assert_eq!(parse("host:http"), Err(SelfAddressError::InvalidPort));
    assert_eq!(parse("host:+80"), Err(SelfAddressError::InvalidPort));
    assert_eq!(parse("[fd00::1]:-1"), Err(SelfAddressError::InvalidPort));
}

#[test]
fn rejects_unbracketed_ipv6() {
    assert_eq!(parse("fd00::1"), Err(SelfAddressError::UnbracketedIpv6));
    assert_eq!(
        parse("fd00::1:41340"),
        Err(SelfAddressError::UnbracketedIpv6)
    );
}

#[test]
fn rejects_invalid_address() {
    assert_eq!(parse(":41340"), Err(SelfAddressError::InvalidAddress));
    assert_eq!(parse("lore 0:41340"), Err(SelfAddressError::InvalidAddress));
    assert_eq!(
        parse("[lore-0]:41340"),
        Err(SelfAddressError::InvalidAddress)
    );
    assert_eq!(
        parse("[fd00::1:41340"),
        Err(SelfAddressError::InvalidAddress)
    );
}

#[test]
fn matches_only_the_same_address_and_port() {
    let address = parse("10.0.0.5:41340").expect("valid");
    assert!(address.matches("10.0.0.5", 41340));
    assert!(!address.matches("10.0.0.5", 41341));
    assert!(!address.matches("10.0.0.6", 41340));
}

#[test]
fn matches_host_names_without_regard_to_case() {
    let address = parse("lore-0.lore:41340").expect("valid");
    assert!(address.matches("Lore-0.LORE", 41340));
    assert!(!address.matches("lore-0.lore.svc", 41340));
}

#[test]
fn matches_ipv6_by_value() {
    let address = parse("[fd00::1]:41340").expect("valid");
    assert!(address.matches("fd00:0::1", 41340));
    assert!(address.matches("[fd00::1]", 41340));
    assert!(!address.matches("fd00::2", 41340));
}
