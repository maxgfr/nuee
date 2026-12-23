//! Signalling of a direct lane between a sharer and a downloader, over loopback endpoints.
//! The data channel itself belongs to the browser (`web/app/lib/rtc.js`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use nuee_net::rtc::RtcKind;
use nuee_net::{Net, NetConfig, RelayChoice};
use nuee_proto::SecretKey;
use nuee_store::lane::SIGNALS_PER_WINDOW;
use nuee_store::{
    HubConfig, LaneClient, StoreError, StoreHub, get_bytes, open_ciphertext, share_bytes,
    share_bytes_direct,
};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(30);

async fn node(seed: u8) -> (Net, StoreHub) {
    let net = Net::bind(NetConfig {
        secret: SecretKey::from_bytes(&[seed; 32]),
        relay: RelayChoice::Disabled,
        relay_only: false,
        alpns: Vec::new(),
    })
    .await
    .expect("bind");
    let hub = StoreHub::memory(&net, HubConfig::default());
    (net, hub)
}

fn knows(a: &Net, b: &Net) {
    let direct = b.endpoint().bound_sockets().into_iter().map(|s| {
        let ip = match s.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        SocketAddr::new(ip, s.port())
    });
    a.add_peer(b.id(), None, direct.collect());
}

fn files() -> Vec<(String, Vec<u8>)> {
    let bin = (0..2_500_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8);
    vec![
        ("notes.txt".to_owned(), b"hello".to_vec()),
        ("data.bin".to_owned(), bin.collect()),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_cross_both_ways_and_the_ranges_make_the_verified_file() {
    let (a, a_hub) = node(1).await;
    let (b, b_hub) = node(2).await;
    knows(&b, &a);
    let (share, mut offers) = share_bytes_direct(&a, &a_hub, &files())
        .await
        .expect("share");
    let link = share.link.clone();

    let (client, mut answers) = timeout(LIMIT, LaneClient::open(&b, &link))
        .await
        .expect("in time")
        .expect("session")
        .expect("the sharer offers a lane");
    assert_eq!(client.provider(), a.id());
    assert!(client.stun().is_empty(), "no third party unless chosen");

    client.send(RtcKind::Offer, "v=0 offer").expect("send");
    let got = timeout(LIMIT, offers.recv()).await.expect("in time");
    let got = got.expect("signal");
    assert_eq!((got.peer, got.kind), (b.id(), RtcKind::Offer));
    assert_eq!(got.payload, "v=0 offer");

    let acceptor = share.serve.acceptor.clone();
    acceptor
        .send_rtc(&b.id(), RtcKind::Answer, "v=0 answer")
        .expect("answer");
    let got = timeout(LIMIT, answers.recv()).await.expect("in time");
    let got = got.expect("signal");
    assert_eq!((got.peer, got.kind), (a.id(), RtcKind::Answer));
    assert_eq!(got.payload, "v=0 answer");

    // What the page writes on the data channel, block by block.
    let mut cipher = Vec::new();
    while (cipher.len() as u64) < link.size {
        let at = cipher.len() as u64;
        let block = a_hub.read_range(link.hash, at, at + (1 << 20)).await;
        let block = block.expect("range");
        assert!(!block.is_empty());
        cipher.extend_from_slice(&block);
    }
    assert_eq!(open_ciphertext(&cipher, &link).expect("opens"), files());

    // The same bytes with one bit changed, or cut short, are refused.
    if let Some(x) = cipher.last_mut() {
        *x ^= 1;
    }
    let bad = open_ciphertext(&cipher, &link);
    assert!(matches!(bad, Err(StoreError::Integrity(_))), "{bad:?}");
    cipher.pop();
    let cut = open_ciphertext(&cipher, &link);
    assert!(matches!(cut, Err(StoreError::Integrity(_))), "{cut:?}");

    // The relayed path still works next to the lane, and dropping the client ends its session.
    let relayed = timeout(LIMIT, get_bytes(&b, &b_hub, &link, |_, _| {})).await;
    assert_eq!(relayed.expect("in time").expect("get"), files());
    drop(client);
    assert!(
        timeout(LIMIT, answers.recv())
            .await
            .expect("ends")
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_share_offers_no_lane() {
    let (a, a_hub) = node(3).await;
    let (b, _) = node(4).await;
    knows(&b, &a);
    let share = share_bytes(&a, &a_hub, &files()).await.expect("share");
    let lane = timeout(LIMIT, LaneClient::open(&b, &share.link)).await;
    assert!(lane.expect("in time").expect("session").is_none());
    let acceptor = &share.serve.acceptor;
    let sent = acceptor.send_rtc(&b.id(), RtcKind::Answer, "v=0");
    assert!(sent.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_without_the_link_secret_cannot_signal() {
    let (a, a_hub) = node(5).await;
    let (b, _) = node(6).await;
    knows(&b, &a);
    let (share, mut offers) = share_bytes_direct(&a, &a_hub, &files())
        .await
        .expect("share");
    let mut link = share.link.clone();
    link.access = [9; 16];
    let lane = timeout(LIMIT, LaneClient::open(&b, &link)).await;
    let lane = lane.expect("in time");
    assert!(matches!(lane, Err(StoreError::Refused)), "{lane:?}");
    assert!(offers.try_recv().is_err());
    let acceptor = &share.serve.acceptor;
    let sent = acceptor.send_rtc(&b.id(), RtcKind::Answer, "v=0");
    assert!(sent.is_err(), "no session, nobody to answer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flood_of_signals_is_cut() {
    let (a, a_hub) = node(7).await;
    let (b, _) = node(8).await;
    knows(&b, &a);
    let (share, mut offers) = share_bytes_direct(&a, &a_hub, &files())
        .await
        .expect("share");
    let (client, _answers) = timeout(LIMIT, LaneClient::open(&b, &share.link))
        .await
        .expect("in time")
        .expect("session")
        .expect("lane");
    for i in 0..SIGNALS_PER_WINDOW + 20 {
        client
            .send(RtcKind::Ice, &format!("{{\"n\":{i}}}"))
            .expect("send");
    }
    let mut seen = 0;
    while let Ok(Some(_)) = timeout(Duration::from_secs(2), offers.recv()).await {
        seen += 1;
    }
    assert_eq!(seen, SIGNALS_PER_WINDOW);
}
