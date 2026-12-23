// @ts-check
// The direct file lane, both sides, over an in-memory RTCPeerConnection: what is asked, what
// is sent, a cut in the middle, and the return to the relay when nothing works.
import { test, beforeEach, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { FILE_FRAME, fetchDirect, shareLanes, stats } from '../app/lib/rtc.js';

/** What the fake network does. */
const net = { up: true, /** @type {number} frames before the channel is cut, once */ cutAfter: Infinity, channels: 0 };

class Channel extends EventTarget {
  /** @param {string} label */
  constructor(label) {
    super();
    this.label = label;
    this.readyState = 'connecting';
    this.bufferedAmount = 0;
    this.bufferedAmountLowThreshold = 0;
    this.binaryType = 'blob';
    /** @type {Channel | null} */
    this.other = null;
    /** @type {null | (() => void)} */
    this.onopen = null;
    /** @type {null | (() => void)} */
    this.onclose = null;
    /** @type {null | ((m: { data: ArrayBuffer }) => void)} */
    this.onmessage = null;
  }
  open() {
    this.readyState = 'open';
    this.onopen?.();
  }
  /** @param {Uint8Array} b */
  send(b) {
    if (this.readyState !== 'open') throw new Error('not open');
    if (b.length === 0 || b.length > FILE_FRAME) throw new Error(`frame of ${b.length} bytes`);
    const data = b.slice().buffer;
    const size = b.length;
    this.bufferedAmount += size;
    setImmediate(() => {
      this.bufferedAmount -= size;
      if (this.bufferedAmount <= this.bufferedAmountLowThreshold) this.dispatchEvent(new Event('bufferedamountlow'));
      if (this.other?.readyState !== 'open') return;
      this.other.onmessage?.({ data });
      if (size > 8) net.cutAfter -= 1;
      if (net.cutAfter > 0) return;
      net.cutAfter = Infinity;
      this.close();
    });
  }
  close() {
    for (const c of [this, this.other]) {
      if (!c || c.readyState === 'closed') continue;
      c.readyState = 'closed';
      setImmediate(() => {
        c.onclose?.();
        c.dispatchEvent(new Event('close'));
      });
    }
  }
}

/** @type {Map<string, Peer>} offers waiting for an answer, by SDP */
const offers = new Map();
let serial = 0;

class Peer {
  constructor() {
    this.connectionState = 'new';
    /** @type {Channel | null} */
    this.channel = null;
    /** @type {null | ((e: { channel: Channel }) => void)} */
    this.ondatachannel = null;
    this.onicecandidate = null;
    this.onconnectionstatechange = null;
    /** @type {Peer | null} */
    this.caller = null;
  }
  /** @param {string} label */
  createDataChannel(label) {
    this.channel = new Channel(label);
    return this.channel;
  }
  async createOffer() {
    serial += 1;
    const sdp = `v=0 offer ${serial}`;
    offers.set(sdp, this);
    return { type: 'offer', sdp };
  }
  async createAnswer() {
    return { type: 'answer', sdp: 'v=0 answer' };
  }
  async setLocalDescription() {}
  async addIceCandidate() {}
  /** @param {{ type: string, sdp: string }} d */
  async setRemoteDescription(d) {
    if (d.type === 'offer') {
      this.caller = offers.get(d.sdp) ?? null;
      const mine = new Channel('nuee');
      const theirs = this.caller?.channel;
      if (!theirs) throw new Error('unknown offer');
      mine.other = theirs;
      theirs.other = mine;
      this.channel = mine;
      this.ondatachannel?.({ channel: mine });
    } else if (net.up) {
      net.channels += 1;
      this.channel?.other?.open();
      this.channel?.open();
    }
  }
  close() {
    this.connectionState = 'closed';
    this.channel?.close();
  }
}

/** Two pages whose iroh workers are played here. @param {Uint8Array} cipher @param {{ offered?: boolean, refuse?: boolean }} [opts] */
function pages(cipher, opts = {}) {
  /** @type {Set<Function>} */
  const sharerEvents = new Set();
  /** @type {Set<Function>} */
  const getterEvents = new Set();
  /** @param {Set<Function>} to @param {string} peer @param {any} a */
  const signal = (to, peer, a) => {
    for (const fn of [...to]) fn({ type: 'rtc', peer, kind: a.kind, payload: a.payload }, 1);
    return null;
  };
  /** @type {string[]} */
  const calls = [];
  /** @param {Set<Function>} own @param {Record<string, (a: any) => unknown>} ops */
  const bridge = (own, ops) =>
    /** @type {any} */ ({
      onEvent(/** @type {Function} */ fn) {
        own.add(fn);
        return () => own.delete(fn);
      },
      async call(/** @type {string} */ op, /** @type {any} */ a) {
        calls.push(op);
        const f = ops[op];
        if (!f) throw new Error(`unexpected ${op}`);
        return f(a);
      },
    });
  const sharer = bridge(sharerEvents, {
    sendRtc: (a) => signal(getterEvents, 'sharer', a),
    shareChunk: (a) => cipher.slice(a.offset, a.offset + a.len),
  });
  const getter = bridge(getterEvents, {
    fetchLane: () => (opts.offered === false ? null : { session: 1, provider: 'sharer', stun: [], size: cipher.length }),
    sendRtc: (a) => signal(sharerEvents, 'getter', a),
    laneOpenFiles: (a) => {
      if (opts.refuse) throw Object.assign(new Error('different bytes'), { code: 'integrity' });
      return { files: [{ name: 'f', bytes: a.cipher }], hash: 'h', verified: true };
    },
    stop: () => null,
  });
  return { sharer, getter, calls };
}

const before = Object.getOwnPropertyDescriptor(globalThis, 'RTCPeerConnection');
beforeEach(() => {
  Object.assign(net, { up: true, cutAfter: Infinity, channels: 0 });
  Object.defineProperty(globalThis, 'RTCPeerConnection', { value: Peer, configurable: true, writable: true });
});
afterEach(() => {
  if (before) Object.defineProperty(globalThis, 'RTCPeerConnection', before);
  else Reflect.deleteProperty(globalThis, 'RTCPeerConnection');
});

/** @param {number} n */
const noise = (n) => Uint8Array.from({ length: n }, (_, i) => (Math.imul(i, 2654435761) >>> 24) & 255);

/** Without a diff of megabytes when it fails. @param {import('../app/api').FetchedFiles | null} got @param {Uint8Array} want */
const same = (got, want) => Buffer.compare(got?.files[0]?.bytes ?? new Uint8Array(), want) === 0;

test('the whole ciphertext crosses the lane, in order, with its progress', async () => {
  const cipher = noise(9_000_123);
  const { sharer, getter, calls } = pages(cipher);
  const lanes = shareLanes(sharer, 1, []);
  /** @type {number[]} */
  const seen = [];
  const got = await fetchDirect(getter, 'F/x', (n, total) => {
    assert.equal(total, cipher.length);
    seen.push(n);
  });
  assert.ok(same(got, cipher));
  assert.equal(seen.at(-1), cipher.length);
  assert.ok(seen.every((n, i) => i === 0 || n > (seen[i - 1] ?? 0)));
  assert.equal(calls.at(-1), 'stop', 'the session is closed');
  lanes.close();
  await new Promise((r) => setTimeout(r, 5));
  assert.equal(stats.open, 0);
});

test('a cut lane goes on from where it stopped', async () => {
  const cipher = noise(3_000_000);
  net.cutAfter = 10;
  const { sharer, getter, calls } = pages(cipher);
  const lanes = shareLanes(sharer, 1, []);
  /** @type {number[]} */
  const seen = [];
  const got = await fetchDirect(getter, 'F/x', (n) => seen.push(n));
  assert.ok(same(got, cipher));
  assert.equal(net.channels, 2);
  assert.equal(seen.filter((n) => n <= 10 * FILE_FRAME).length, 10, 'nothing is received twice');
  assert.equal(calls.filter((c) => c === 'fetchLane').length, 1);
  lanes.close();
});

test('the relay takes over when the sharer offers no lane, or sent something else', async () => {
  const none = pages(noise(1000), { offered: false });
  assert.equal(await fetchDirect(none.getter, 'F/x', () => {}), null);
  assert.deepEqual(none.calls, ['fetchLane']);

  const bad = pages(noise(1000), { refuse: true });
  const lanes = shareLanes(bad.sharer, 1, []);
  assert.equal(await fetchDirect(bad.getter, 'F/x', () => {}), null, 'refused bytes are never returned');
  lanes.close();
});

test('a network that blocks direct connections is given up after a few seconds', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  net.up = false;
  const { sharer, getter } = pages(noise(1000));
  const lanes = shareLanes(sharer, 1, []);
  let done = false;
  const got = fetchDirect(getter, 'F/x', () => {}).then((r) => {
    done = true;
    return r;
  });
  for (let i = 0; i < 20; i += 1) await new Promise((r) => setImmediate(r));
  assert.equal(done, false);
  t.mock.timers.tick(8000);
  assert.equal(await got, null);
  lanes.close();
});
