// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use lore_revision::cluster::peer::Locality;
use lore_revision::cluster::self_address::SelfAddress;
use lore_revision::cluster::topology::Topology;
use lore_server::topology::FixedTopologySettings;
use lore_server::topology::PeerSettings;
use lore_server::topology::fixed::*;

#[test]
fn test_fixed_topology_from_config() {
    let config = FixedTopologySettings {
        peers: vec![
            PeerSettings {
                address: "192.168.1.10".to_string(),
                port: 9090,
                locality: Locality::SameRegion,
            },
            PeerSettings {
                address: "192.168.1.11".to_string(),
                port: 9091,
                locality: Locality::SameRegion,
            },
        ],
    };

    let topology = FixedTopology::from_settings(&config, &other_self_address());
    assert!(!topology.supports_refresh_loop());
}

#[test]
fn test_fixed_topology_empty_peers_succeeds() {
    // Empty peers should succeed - an empty topology is valid
    // (though perhaps not useful in practice)
    let config = FixedTopologySettings { peers: vec![] };

    let _ = FixedTopology::from_settings(&config, &other_self_address());
}

#[tokio::test]
async fn test_fixed_topology_does_not_support_refresh_loop() {
    let config = FixedTopologySettings {
        peers: vec![PeerSettings {
            address: "localhost".to_string(),
            port: 9090,
            locality: Locality::SameRegion,
        }],
    };

    let topology = FixedTopology::from_settings(&config, &other_self_address());

    assert!(!topology.supports_refresh_loop());

    // refresh loop is not supported and should result in an error
    let result = topology.refresh_loop().await;
    assert!(result.is_err(), "Expected error, got: {result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fixed_topology_subscribe_receives_peers_immediately() {
    let config = FixedTopologySettings {
        peers: vec![
            PeerSettings {
                address: "192.168.1.10".to_string(),
                port: 9090,
                locality: Locality::SameRegion,
            },
            PeerSettings {
                address: "192.168.1.11".to_string(),
                port: 9091,
                locality: Locality::SameRegion,
            },
        ],
    };
    let topology = FixedTopology::from_settings(&config, &other_self_address());

    let mut receiver = topology.subscribe_to_peer_refreshes();

    // Should receive the peers immediately with a reasonable timeout
    let result = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("Timeout waiting for peers - should receive immediately");

    match result {
        Ok(peers) => {
            assert_eq!(peers.len(), 2);

            let peer1 = peers.iter().find(|p| p.address == "192.168.1.10");
            let peer2 = peers.iter().find(|p| p.address == "192.168.1.11");

            assert!(peer1.is_some(), "Expected peer with address 192.168.1.10");
            assert!(peer2.is_some(), "Expected peer with address 192.168.1.11");

            let peer1 = peer1.expect("peer1 should exist");
            let peer2 = peer2.expect("peer2 should exist");

            assert_eq!(peer1.port, 9090);
            assert_eq!(peer2.port, 9091);
            assert!(peer1.id.contains("192.168.1.10:9090"));
            assert!(peer2.id.contains("192.168.1.11:9091"));
        }
        Err(e) => panic!("Broadcast receive error: {e:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fixed_topology_peer_info_format() {
    let config = FixedTopologySettings {
        peers: vec![PeerSettings {
            address: "test-host".to_string(),
            port: 1234,
            locality: Locality::SameRegion,
        }],
    };
    let topology = FixedTopology::from_settings(&config, &other_self_address());

    let mut receiver = topology.subscribe_to_peer_refreshes();

    let result = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("Timeout waiting for peers");

    match result {
        Ok(peers) => {
            assert_eq!(peers.len(), 1);
            let peer = peers.iter().next().expect("Should have one peer");

            assert_eq!(peer.id, "FixedPeer (SameRegion) test-host:1234");
            assert_eq!(peer.address, "test-host");
            assert_eq!(peer.port, 1234);
        }
        Err(e) => panic!("Broadcast receive error: {e:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fixed_topology_multiple_subscribers() {
    let config = FixedTopologySettings {
        peers: vec![PeerSettings {
            address: "multi-test".to_string(),
            port: 5000,
            locality: Locality::SameRegion,
        }],
    };
    let topology = FixedTopology::from_settings(&config, &other_self_address());

    // Create multiple subscribers
    let mut receiver1 = topology.clone().subscribe_to_peer_refreshes();
    let mut receiver2 = topology.subscribe_to_peer_refreshes();

    // Both should receive peers
    let result1 = tokio::time::timeout(Duration::from_secs(1), receiver1.recv()).await;
    let result2 = tokio::time::timeout(Duration::from_secs(1), receiver2.recv()).await;

    match (result1, result2) {
        (Ok(Ok(peers1)), Ok(Ok(peers2))) => {
            assert_eq!(peers1.len(), 1);
            assert_eq!(peers2.len(), 1);
            assert_eq!(peers1, peers2);
        }
        _ => panic!("Both receivers should receive peers"),
    }
}

/// A self address that no peer in these tests has.
fn other_self_address() -> SelfAddress {
    "self.example.com:41340"
        .parse()
        .expect("valid self address")
}

async fn subscribed_peers(
    config: &FixedTopologySettings,
    self_address: &SelfAddress,
) -> Vec<(String, u16)> {
    let mut receiver =
        FixedTopology::from_settings(config, self_address).subscribe_to_peer_refreshes();
    let peers = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("Timeout waiting for peers")
        .expect("Broadcast receive error");
    let mut endpoints: Vec<(String, u16)> = peers
        .into_iter()
        .map(|peer| (peer.address, peer.port))
        .collect();
    endpoints.sort();
    endpoints
}

fn peer(address: &str, port: u16) -> PeerSettings {
    PeerSettings {
        address: address.to_string(),
        port,
        locality: Locality::SameRegion,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fixed_topology_top_level_self_address_leaves_out_only_that_address_and_port() {
    let config = FixedTopologySettings {
        peers: vec![
            peer("lore-0.lore", 41340),
            peer("lore-1.lore", 41340),
            peer("lore-1.lore", 41341),
        ],
    };
    let self_address: SelfAddress = "lore-1.lore:41340".parse().expect("valid self address");

    assert_eq!(
        subscribed_peers(&config, &self_address).await,
        vec![
            ("lore-0.lore".to_string(), 41340),
            ("lore-1.lore".to_string(), 41341)
        ]
    );
}
