// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use crate::remote::network::UdsAcceptError;
use crate::remote::network::UdsConnectionError;
use crate::remote::network::UdsListenerError;

pub fn uds_supported() -> bool {
    false
}

pub struct UdsListener {}

pub struct UdsListenerClaim {}

impl UdsListenerClaim {
    pub fn listen(self) -> Result<UdsListener, UdsListenerError> {
        panic!("Networking not supported on this OS")
    }
}

impl UdsListener {
    pub fn claim(_name: &str) -> Result<Option<UdsListenerClaim>, UdsListenerError> {
        panic!("Networking not supported on this OS")
    }

    pub fn new(_name: &str) -> Result<UdsListener, UdsListenerError> {
        panic!("Networking not supported on this OS")
    }

    pub fn accept(&self) -> Result<UdsStream, UdsAcceptError> {
        panic!("Networking not supported on this OS")
    }
}

pub struct UdsStream {}

impl UdsStream {
    #[allow(unreachable_code)]
    pub fn writer(&mut self) -> &mut impl std::io::Write {
        panic!("Networking not supported on this OS");
        Box::leak(Box::<Vec<u8>>::new(Vec::new()))
    }

    #[allow(unreachable_code)]
    pub fn reader(&mut self) -> &mut impl std::io::Read {
        panic!("Networking not supported on this OS");
        &mut Box::leak(Box::<Vec<u8>>::new(Vec::new())).as_slice()
    }

    pub fn drain_before_close(
        self,
        _within: std::time::Duration,
    ) -> impl std::future::Future<Output = ()> {
        async { panic!("Networking not supported on this OS") }
    }

    pub fn try_clone(&self) -> std::io::Result<Self> {
        panic!("Networking not supported on this OS")
    }

    pub fn connect(_name: &str) -> Result<UdsStream, UdsConnectionError> {
        panic!("Networking not supported on this OS")
    }
}
