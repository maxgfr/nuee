// @ts-check
// Direct lanes over one WebRTC data channel each: between a joined page and a presenter page,
// and between a page that shares files and the page that downloads them.
// RTCPeerConnection lives here, on the main thread (workers cannot create one in every
// browser); frames cross to the iroh worker with postMessage through the bridge. Signalling
// goes through iroh (sendRtc / `rtc` events). Only STUN URLs announced by the other side are
// used, none by default (host candidates only), and never a TURN server.
//
// Job lane (crates/nuee-net/src/rtc.rs): the worker sends its results on the channel,
// the presenter acknowledges each one; when the channel closes, unacknowledged results go
// again through iroh and the presenter ignores a second copy of a settled lease.
//
// File lane: the downloader sends the offset it wants (u64, little-endian), the sharer writes
// the ciphertext from there to its end, in frames of FILE_FRAME bytes at most. The downloader
// asks the iroh worker to check the whole against the link (size and BLAKE3) and to decrypt it;
// anything that goes wrong sends it back to the relay.
/** @typedef {import('./bridge.js').Bridge} Bridge */
/** @typedef {import('../api').NueeEvent} NueeEvent */
/** @typedef {import('../api').FetchedFiles} FetchedFiles */

/** Peer connections a presenter accepts at once. */
export const MAX_LANES = 64;
/** How long a joined page waits for its lane before taking work through iroh only. */
export const LANE_WAIT_MS = 8000;
/** Largest frame of a file lane: every browser accepts it. */
export const FILE_FRAME = 64 * 1024;
/** Ciphertext read from the iroh worker at once. */
const FILE_BLOCK = 1024 * 1024;
/** Bytes queued in the data channel above which the sharer waits. */
const FILE_QUEUE = 4 * 1024 * 1024;
/** A file lane that brings nothing for this long is given up. */
export const FILE_STALL_MS = 15_000;

/** Counters for the live views (and the e2e checks). */
export const stats = { created: 0, opened: 0, open: 0, framesIn: 0, framesOut: 0 };

/** Every live lane, closed together on page hide. @type {Set<{ close(): void }>} */
const live = new Set();

if (typeof addEventListener === 'function') {
  addEventListener('pagehide', () => closeAll());
}

if (typeof location !== 'undefined' && new URL(location.href).searchParams.get('e2e') === '1') {
  /** @type {Record<string, unknown>} */ (/** @type {unknown} */ (globalThis)).nueeRtc = { stats, closeAll };
}

/** Closes every lane of this page. */
export function closeAll() {
  for (const l of [...live]) l.close();
}

/** @param {string[]} stun @returns {RTCIceServer[]} */
export function iceServers(stun) {
  return stun.filter((u) => /^stuns?:/i.test(u)).map((urls) => ({ urls }));
}

/** @param {RTCIceCandidate | null} c */
function candidatePayload(c) {
  return c ? JSON.stringify(c.toJSON()) : '';
}

/** @param {MessageEvent} e */
function frameOf(e) {
  return e.data instanceof ArrayBuffer ? new Uint8Array(e.data) : null;
}

/**
 * Applies remote candidates once the remote description is set.
 * @param {RTCPeerConnection} pc
 */
function candidateQueue(pc) {
  /** @type {RTCIceCandidateInit[]} */
  let waiting = [];
  let ready = false;
  /** @param {RTCIceCandidateInit} c */
  const add = (c) =>
    pc.addIceCandidate(c).catch((e) => console.warn('ICE candidate refused', e));
  return {
    /** @param {string} payload */
    push(payload) {
      if (payload === '') return;
      const c = /** @type {RTCIceCandidateInit} */ (JSON.parse(payload));
      if (ready) add(c);
      else waiting.push(c);
    },
    flush() {
      ready = true;
      for (const c of waiting) add(c);
      waiting = [];
    },
  };
}

/**
 * Answers the offers received by a session, one lane per peer.
 * @param {Bridge} bridge
 * @param {number} session
 * @param {string[]} stun
 * @param {(dc: RTCDataChannel, peer: string) => void} serve sets `onmessage` of a peer's channel
 */
function answerOffers(bridge, session, stun, serve) {
  /** @type {Map<string, { pc: RTCPeerConnection, ice: ReturnType<typeof candidateQueue> }>} */
  const peers = new Map();

  /** @param {string} peer */
  const drop = (peer) => {
    const p = peers.get(peer);
    if (!p) return;
    peers.delete(peer);
    p.pc.close();
  };

  /** @param {string} peer @param {string} sdp */
  async function answer(peer, sdp) {
    drop(peer);
    if (peers.size >= MAX_LANES) return;
    const pc = new RTCPeerConnection({ iceServers: iceServers(stun) });
    stats.created += 1;
    const ice = candidateQueue(pc);
    peers.set(peer, { pc, ice });
    // A peer that dials again gets a new connection: events of the old one must not drop it.
    const dropThis = () => {
      if (peers.get(peer)?.pc === pc) drop(peer);
    };
    pc.onicecandidate = (e) => {
      bridge.call('sendRtc', { session, peer, kind: 'ice', payload: candidatePayload(e.candidate) }).catch((err) => console.warn('signalling', err));
    };
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === 'failed' || pc.connectionState === 'closed') dropThis();
    };
    pc.ondatachannel = (ev) => {
      const dc = ev.channel;
      if (dc.label !== 'nuee') {
        dc.close();
        return;
      }
      dc.binaryType = 'arraybuffer';
      dc.onopen = () => {
        stats.opened += 1;
        stats.open += 1;
      };
      dc.onclose = () => {
        stats.open = Math.max(0, stats.open - 1);
        dropThis();
      };
      serve(dc, peer);
    };
    await pc.setRemoteDescription({ type: 'offer', sdp });
    ice.flush();
    const local = await pc.createAnswer();
    await pc.setLocalDescription(local);
    await bridge.call('sendRtc', { session, peer, kind: 'answer', payload: local.sdp ?? '' });
  }

  const unsubscribe = bridge.onEvent((e, s) => {
    if (s !== session) return;
    if (e.type === 'peerLeft') drop(e.peer);
    if (e.type !== 'rtc') return;
    if (e.kind === 'offer') {
      answer(e.peer, e.payload).catch((err) => {
        console.warn('WebRTC answer failed', err);
        drop(e.peer);
      });
    } else if (e.kind === 'ice') {
      const p = peers.get(e.peer);
      if (p) p.ice.push(e.payload);
    }
  });

  const handle = {
    close() {
      live.delete(handle);
      unsubscribe();
      for (const peer of [...peers.keys()]) drop(peer);
    },
  };
  live.add(handle);
  return handle;
}

/**
 * The presenter side: answers the offers of its workers and serves their lanes.
 * @param {Bridge} bridge
 * @param {number} session the host session
 * @param {string[]} stun
 * @param {(peer: string) => void} [onResult] called for each result received on a lane
 */
export function hostLanes(bridge, session, stun, onResult) {
  return answerOffers(bridge, session, stun, (dc, peer) => {
    dc.onmessage = (m) => {
      const frame = frameOf(m);
      if (!frame) return;
      bridge.call('laneFrame', { session, peer, frame }, { move: true }).then(
        (ack) => {
          if (!ack || dc.readyState !== 'open') return;
          stats.framesIn += 1;
          dc.send(ack);
          if (onResult) onResult(peer);
        },
        (err) => {
          console.warn('lane frame refused', err);
          dc.close();
        },
      );
    };
  });
}

/** Resolves once `dc` has room again, or is closed. @param {RTCDataChannel} dc */
function drained(dc) {
  return new Promise((resolve) => {
    const done = () => {
      dc.removeEventListener('bufferedamountlow', done);
      dc.removeEventListener('close', done);
      resolve(undefined);
    };
    dc.addEventListener('bufferedamountlow', done);
    dc.addEventListener('close', done);
  });
}

/**
 * The sharing side: writes the ciphertext of the share to every admitted downloader that asks.
 * @param {Bridge} bridge
 * @param {number} session a share session started with `direct`
 * @param {string[]} stun
 */
export function shareLanes(bridge, session, stun) {
  return answerOffers(bridge, session, stun, (dc) => {
    let asked = false;
    /** @param {number} offset */
    const write = async (offset) => {
      dc.bufferedAmountLowThreshold = FILE_QUEUE / 4;
      for (let at = offset; ; ) {
        const block = await bridge.call('shareChunk', { session, offset: at, len: FILE_BLOCK });
        if (block.length === 0) return;
        for (let i = 0; i < block.length; i += FILE_FRAME) {
          if (dc.bufferedAmount > FILE_QUEUE) await drained(dc);
          if (dc.readyState !== 'open') return;
          dc.send(/** @type {ArrayBufferView<ArrayBuffer>} */ (block.subarray(i, i + FILE_FRAME)));
          stats.framesOut += 1;
        }
        at += block.length;
      }
    };
    dc.onmessage = (m) => {
      const ask = frameOf(m);
      // One request per channel; a downloader that wants another range opens a new one.
      if (!ask || ask.length !== 8 || asked) {
        dc.close();
        return;
      }
      asked = true;
      write(Number(new DataView(ask.buffer).getBigUint64(0, true))).catch((e) => {
        console.warn('direct sending stopped', e);
        dc.close();
      });
    };
  });
}

/**
 * Offers a lane to `peer` through the signalling of `session`.
 * @param {Bridge} bridge
 * @param {number} session
 * @param {string} peer
 * @param {string[]} stun
 * @param {{ open(): void, frame(f: Uint8Array): void, down(): void }} on `down` is called once
 */
function dial(bridge, session, peer, stun, on) {
  const pc = new RTCPeerConnection({ iceServers: iceServers(stun) });
  stats.created += 1;
  const ice = candidateQueue(pc);
  const dc = pc.createDataChannel('nuee', { ordered: true });
  dc.binaryType = 'arraybuffer';
  let closed = false;

  const unsubscribe = bridge.onEvent((e, s) => {
    if (s !== session || e.type !== 'rtc' || e.peer !== peer) return;
    if (e.kind === 'answer') {
      pc.setRemoteDescription({ type: 'answer', sdp: e.payload }).then(
        () => ice.flush(),
        (err) => {
          console.warn('WebRTC answer refused', err);
          handle.close();
        },
      );
    } else if (e.kind === 'ice') {
      ice.push(e.payload);
    }
  });

  pc.onicecandidate = (e) => {
    bridge.call('sendRtc', { session, peer, kind: 'ice', payload: candidatePayload(e.candidate) }).catch((err) => console.warn('signalling', err));
  };
  pc.onconnectionstatechange = () => {
    if (pc.connectionState === 'failed') handle.close();
  };
  dc.onopen = () => on.open();
  dc.onclose = () => handle.close();
  dc.onmessage = (m) => {
    const frame = frameOf(m);
    if (frame) on.frame(frame);
  };

  const handle = {
    dc,
    close() {
      if (closed) return;
      closed = true;
      live.delete(handle);
      unsubscribe();
      on.down();
      pc.close();
    },
  };
  live.add(handle);

  (async () => {
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await bridge.call('sendRtc', { session, peer, kind: 'offer', payload: offer.sdp ?? '' });
  })().catch((e) => {
    console.warn('WebRTC offer failed', e);
    handle.close();
  });
  return handle;
}

/**
 * The joined side: opens the lane to the coordinator. `onSettled(open)` is called once,
 * when the lane opened or when it could not (then everything stays on iroh).
 * @param {Bridge} bridge
 * @param {number} session the join session
 * @param {string} coordinator endpoint id of the coordinator
 * @param {string[]} stun
 * @param {(open: boolean) => void} onSettled
 */
export function joinLane(bridge, session, coordinator, stun, onSettled) {
  let settled = false;
  let up = false;
  /** @param {boolean} open */
  const settle = (open) => {
    if (settled) return;
    settled = true;
    clearTimeout(timer);
    onSettled(open);
  };
  const timer = setTimeout(() => settle(false), LANE_WAIT_MS);

  const down = () => {
    if (up) {
      up = false;
      stats.open = Math.max(0, stats.open - 1);
      bridge.call('laneClosed', { session }).catch((e) => console.warn('lane fallback', e));
    }
    settle(false);
  };

  const unsubscribe = bridge.onEvent((e, s) => {
    if (s !== session || e.type !== 'lane') return;
    if (lane.dc.readyState === 'open') {
      lane.dc.send(/** @type {ArrayBufferView<ArrayBuffer>} */ (e.frame));
      stats.framesOut += 1;
    } else {
      down();
    }
  });

  const lane = dial(bridge, session, coordinator, stun, {
    open() {
      bridge.call('laneOpen', { session }).then(
        () => {
          up = true;
          stats.opened += 1;
          stats.open += 1;
          settle(true);
        },
        (e) => {
          console.warn('lane not opened', e);
          lane.close();
        },
      );
    },
    frame(frame) {
      bridge.call('laneFrame', { session, frame }, { move: true }).catch((e) => console.warn('lane ack', e));
    },
    down() {
      unsubscribe();
      down();
    },
  });
  return lane;
}

/**
 * Receives `into` from byte `from` over one new lane; resolves with the offset reached, which
 * is `into.length` when everything arrived.
 * @param {Bridge} bridge
 * @param {number} session
 * @param {{ provider: string, stun: string[] }} peer
 * @param {Uint8Array} into
 * @param {number} from
 * @param {(got: number) => void} onGot
 * @returns {Promise<number>}
 */
function receive(bridge, session, peer, into, from, onGot) {
  return new Promise((resolve) => {
    let got = from;
    let up = false;
    /** @param {number} ms */
    const watch = (ms) => setTimeout(() => lane.close(), ms);
    const lane = dial(bridge, session, peer.provider, peer.stun, {
      open() {
        up = true;
        stats.opened += 1;
        stats.open += 1;
        const ask = new Uint8Array(8);
        new DataView(ask.buffer).setBigUint64(0, BigInt(from), true);
        lane.dc.send(ask);
      },
      frame(frame) {
        clearTimeout(timer);
        if (frame.length > into.length - got) {
          lane.close();
          return;
        }
        into.set(frame, got);
        got += frame.length;
        stats.framesIn += 1;
        onGot(got);
        if (got === into.length) lane.close();
        else timer = watch(FILE_STALL_MS);
      },
      down() {
        clearTimeout(timer);
        if (up) stats.open = Math.max(0, stats.open - 1);
        resolve(got);
      },
    });
    let timer = watch(LANE_WAIT_MS);
  });
}

/**
 * Downloads the files of an `F` link over a direct lane. Resolves with null when the sharer
 * offers none, when no channel opens or when what arrived is not what the link names: the
 * caller then goes through the relay.
 * @param {Bridge} bridge
 * @param {string} link
 * @param {(got: number, total: number) => void} onProgress
 * @returns {Promise<FetchedFiles | null>}
 */
export async function fetchDirect(bridge, link, onProgress) {
  const lane = await bridge.call('fetchLane', { link });
  if (!lane) return null;
  const { session, size } = lane;
  try {
    const cipher = new Uint8Array(size);
    let got = 0;
    // A cut lane is dialled again from where it stopped, as long as each one brings something.
    while (got < size) {
      const before = got;
      got = await receive(bridge, session, lane, cipher, got, (n) => onProgress(n, size));
      if (got === before) return null;
    }
    return await bridge.call('laneOpenFiles', { session, cipher }, { move: true });
  } catch (e) {
    console.warn('direct download failed', e);
    return null;
  } finally {
    bridge.call('stop', { session }).catch((e) => console.warn('stop', e));
  }
}
