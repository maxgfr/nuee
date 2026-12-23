//! Signalling for a direct WebRTC data channel between the tab that shares a file and the
//! peer that downloads it. The descriptions and candidates travel on the files session
//! (`nuee/job/0`, end-to-end encrypted by iroh) of a peer that proved the link's access
//! secret; the ciphertext then crosses the data channel, and the downloader checks it
//! against the link exactly as it does for bytes that came through iroh.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use n0_future::time::Instant;
use nuee_net::rtc::RtcKind;
use nuee_net::{Net, recv_msg, send_msg};
use nuee_proto::limits::MAX_MSG;
use nuee_proto::{BoundedString, EndpointId, FileInfo, FileLink, Msg, RtcSignal};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::StoreError;
use crate::share::{open_session, worst_of};

/// Signals accepted from one session per [`SIGNAL_WINDOW`]; the rest is dropped.
pub const SIGNALS_PER_WINDOW: u32 = 64;
/// See [`SIGNALS_PER_WINDOW`].
pub const SIGNAL_WINDOW: Duration = Duration::from_secs(60);

/// A signalling message received from an admitted peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneSignal {
    /// Who sent it.
    pub peer: EndpointId,
    /// Offer, answer or candidate.
    pub kind: RtcKind,
    /// SDP, or a candidate in JSON; not checked yet (see `nuee_net::rtc::check_signal`).
    pub payload: String,
}

/// Counts the signals of one session.
#[derive(Debug)]
pub(crate) struct SignalBudget {
    start: Instant,
    seen: u32,
}

impl SignalBudget {
    pub(crate) fn new() -> SignalBudget {
        SignalBudget {
            start: Instant::now(),
            seen: 0,
        }
    }

    /// Whether one more signal may pass now.
    pub(crate) fn take(&mut self) -> bool {
        if self.start.elapsed() >= SIGNAL_WINDOW {
            *self = SignalBudget::new();
        }
        self.seen = self.seen.saturating_add(1);
        self.seen <= SIGNALS_PER_WINDOW
    }
}

fn wrap(from_or_to: EndpointId, kind: RtcKind, payload: &str) -> Result<Msg, StoreError> {
    let payload = BoundedString::try_from(payload)
        .map_err(|e| StoreError::Store(format!("signalling payload: {e}")))?;
    Ok(kind.wrap(RtcSignal {
        peer: from_or_to,
        payload,
    }))
}

/// The sharing side: hands the signals of admitted peers to the page, and the page's
/// answers to the right session.
#[derive(Debug)]
pub(crate) struct Lanes {
    own: EndpointId,
    events: UnboundedSender<LaneSignal>,
    peers: Mutex<HashMap<EndpointId, UnboundedSender<Msg>>>,
}

impl Lanes {
    pub(crate) fn new(own: EndpointId) -> (Lanes, UnboundedReceiver<LaneSignal>) {
        let (events, rx) = unbounded_channel();
        let lanes = Lanes {
            own,
            events,
            peers: Mutex::new(HashMap::new()),
        };
        (lanes, rx)
    }

    fn peers(&self) -> MutexGuard<'_, HashMap<EndpointId, UnboundedSender<Msg>>> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `peer` opened a session whose outgoing messages are taken from `tx`.
    pub(crate) fn attach(&self, peer: EndpointId, tx: UnboundedSender<Msg>) {
        self.peers().insert(peer, tx);
    }

    /// That session ended; a newer one of the same peer stays.
    pub(crate) fn detach(&self, peer: &EndpointId, tx: &UnboundedSender<Msg>) {
        let mut peers = self.peers();
        if peers.get(peer).is_some_and(|cur| cur.same_channel(tx)) {
            peers.remove(peer);
        }
    }

    /// A signal arrived from `peer`.
    pub(crate) fn received(&self, peer: EndpointId, kind: RtcKind, signal: RtcSignal) {
        let signal = LaneSignal {
            peer,
            kind,
            payload: signal.payload.into_inner(),
        };
        if self.events.send(signal).is_err() {
            tracing::debug!(%peer, "nobody listens to signalling any more");
        }
    }

    pub(crate) fn send(
        &self,
        peer: &EndpointId,
        kind: RtcKind,
        payload: &str,
    ) -> Result<(), StoreError> {
        let msg = wrap(self.own, kind, payload)?;
        let gone = || StoreError::Unreachable(format!("{peer} left"));
        let peers = self.peers();
        let tx = peers.get(peer).ok_or_else(gone)?;
        tx.send(msg).map_err(|_| gone())
    }
}

/// The downloading side: an open files session with a provider that offers a direct lane.
/// Dropping it says goodbye.
#[derive(Debug)]
pub struct LaneClient {
    provider: EndpointId,
    stun: Vec<String>,
    out: UnboundedSender<Msg>,
}

impl LaneClient {
    /// Opens a session with the first provider of `link` that offers a lane for exactly the
    /// blob of the link. `None` when providers answer but none offers one. The receiver
    /// yields the provider's signals and ends with the session.
    pub async fn open(
        net: &Net,
        link: &FileLink,
    ) -> Result<Option<(LaneClient, UnboundedReceiver<LaneSignal>)>, StoreError> {
        let want = FileInfo {
            hash: link.hash,
            size: link.size,
        };
        let mut answered = false;
        let mut worst = None;
        for provider in link.providers.as_slice() {
            let mut session = match open_session(net, provider, &link.access).await {
                Ok(s) => s,
                Err(e) => {
                    worst = Some(worst_of(worst, e));
                    continue;
                }
            };
            answered = true;
            let Some(stun) = session.lane.take().filter(|_| session.file == Some(want)) else {
                session.end().await;
                continue;
            };
            let id = provider.id;
            let (out, mut outgoing) = unbounded_channel::<Msg>();
            let (events, signals) = unbounded_channel();
            n0_future::task::spawn(async move {
                let (recv, send) = (&mut session.recv, &mut session.send);
                let reading = async {
                    let mut budget = SignalBudget::new();
                    while let Ok(msg) = recv_msg::<Msg>(recv, MAX_MSG).await {
                        let Some((kind, signal)) = RtcKind::split(msg) else {
                            break;
                        };
                        let signal = LaneSignal {
                            peer: id,
                            kind,
                            payload: signal.payload.into_inner(),
                        };
                        if budget.take() && events.send(signal).is_err() {
                            break;
                        }
                    }
                };
                let writing = async {
                    while let Some(msg) = outgoing.recv().await {
                        if let Err(e) = send_msg(send, &msg).await {
                            tracing::debug!("signal not delivered: {e}");
                            break;
                        }
                    }
                };
                n0_future::future::race(reading, writing).await;
                session.end().await;
            });
            let client = LaneClient {
                provider: id,
                stun,
                out,
            };
            return Ok(Some((client, signals)));
        }
        match worst {
            Some(e) if !answered => Err(e),
            None if !answered => Err(StoreError::NoProvider),
            _ => Ok(None),
        }
    }

    /// The provider at the other end.
    pub fn provider(&self) -> EndpointId {
        self.provider
    }

    /// STUN servers the provider announced; none unless it chose some.
    pub fn stun(&self) -> &[String] {
        &self.stun
    }

    /// Sends a signal to the provider.
    pub fn send(&self, kind: RtcKind, payload: &str) -> Result<(), StoreError> {
        self.out
            .send(wrap(self.provider, kind, payload)?)
            .map_err(|_| StoreError::Unreachable(format!("{} left", self.provider)))
    }
}
