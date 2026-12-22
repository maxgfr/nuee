//! Which TLS key exchange a connection really uses: the post-quantum hybrid between two nodes of
//! this version, an elliptic curve with a peer that knows nothing else (releases up to 0.10.x).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Connection, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, TransportAddr};
use nuee_net::{Net, NetConfig, RelayChoice};
use nuee_proto::{ALPN_JOB, SecretKey};
use rustls::NamedGroup;

const HYBRID: NamedGroup = NamedGroup::X25519MLKEM768;

async fn node(seed: u8) -> Endpoint {
    Net::bind(NetConfig {
        secret: SecretKey::from_bytes(&[seed; 32]),
        relay: RelayChoice::Disabled,
        relay_only: false,
        alpns: vec![ALPN_JOB.to_vec()],
    })
    .await
    .expect("bind")
    .endpoint()
    .clone()
}

/// A peer that knows the elliptic curves only, as nodes did before the hybrid exchange.
async fn classical_peer(seed: u8) -> Endpoint {
    let mut provider = (*iroh_relay::tls::default_provider()).clone();
    provider.kx_groups.retain(|group| group.name() != HYBRID);
    assert!(!provider.kx_groups.is_empty());
    Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::from_bytes(&[seed; 32]))
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![ALPN_JOB.to_vec()])
        .crypto_provider(Arc::new(provider))
        .bind()
        .await
        .expect("bind")
}

fn group(conn: &Connection) -> Option<NamedGroup> {
    conn.handshake_data()?
        .downcast::<noq::crypto::rustls::HandshakeData>()
        .ok()?
        .negotiated_key_exchange_group
}

/// Connects `client` to `server`, passes a message, and returns the group each side negotiated.
async fn negotiate(client: &Endpoint, server: &Endpoint) -> [Option<NamedGroup>; 2] {
    let port = server
        .bound_sockets()
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .expect("an IPv4 socket")
        .port();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let addr = EndpointAddr::from_parts(server.id(), [TransportAddr::Ip(addr)]);
    let exchange = async {
        tokio::join!(
            async {
                let conn = client.connect(addr, ALPN_JOB).await.expect("connect");
                let mut send = conn.open_uni().await.expect("open");
                send.write_all(b"hello").await.expect("write");
                send.finish().expect("finish");
                let group = group(&conn);
                conn.closed().await;
                group
            },
            async {
                let incoming = server.accept().await.expect("incoming");
                let conn = incoming.await.expect("accept");
                let mut recv = conn.accept_uni().await.expect("stream");
                assert_eq!(recv.read_to_end(16).await.expect("read"), b"hello");
                let group = group(&conn);
                conn.close(0u32.into(), b"done");
                group
            }
        )
    };
    let (client, server) = tokio::time::timeout(Duration::from_secs(20), exchange)
        .await
        .expect("the handshake ends");
    [client, server]
}

#[tokio::test]
async fn two_nodes_negotiate_the_post_quantum_hybrid() {
    let (a, b) = (node(1).await, node(2).await);
    assert_eq!(negotiate(&a, &b).await, [Some(HYBRID); 2]);
}

#[tokio::test]
async fn a_classical_peer_still_connects_both_ways() {
    let (new, old) = (node(3).await, classical_peer(4).await);
    // Which curve comes first depends on the TLS library each side was built with.
    for (client, server) in [(&new, &old), (&old, &new)] {
        let [seen_by_client, seen_by_server] = negotiate(client, server).await;
        assert_eq!(seen_by_client, seen_by_server);
        assert!(
            matches!(
                seen_by_client,
                Some(NamedGroup::X25519 | NamedGroup::secp256r1 | NamedGroup::secp384r1)
            ),
            "{seen_by_client:?}"
        );
    }
}
