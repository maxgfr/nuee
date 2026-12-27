// Train together: a Chromium page runs the DiLoCo demo (toy trainer on optdigits) for a Firefox
// tab and a CLI worker. The loss falls round after round, the final test accuracy reaches the
// toy trainer's threshold, and recomputed deltas all matched.
import { test, expect } from '@playwright/test';
import { Harness, pageUrl, services } from './helpers.mjs';

/** Accuracy a 4-worker DiLoCo run of the demo reaches (crates/nuee-exec/tests/toy_trainer.rs). */
const MIN_ACCURACY = 0.85;

/** @param {number} n unsigned LEB128 */
function leb(n) {
  const out = [];
  let v = n;
  do {
    out.push((v & 0x7f) | (v > 0x7f ? 0x80 : 0));
    v >>>= 7;
  } while (v > 0);
  return out;
}

/** @param {bigint} n signed LEB128 of a positive number */
function sleb(n) {
  const out = [];
  let v = n;
  while (v > 0x3fn) {
    out.push(Number(v & 0x7fn) | 0x80);
    v >>= 7n;
  }
  return [...out, Number(v)];
}

/** One f32 tensor of `n` zeros, as safetensors. @param {number} n */
function zeros(n) {
  const json = JSON.stringify({ w: { dtype: 'F32', shape: [n], data_offsets: [0, 4 * n] } });
  const head = Buffer.from(json.padEnd(Math.ceil(json.length / 8) * 8));
  const len = Buffer.alloc(8);
  len.writeBigUInt64LE(BigInt(head.length));
  return Buffer.concat([len, head, Buffer.alloc(4 * n)]);
}

/**
 * A trainer that answers any lease with the same f32 delta of one tensor of `n` values: the
 * first is 1, the others 0. Its memory is zeroed, so only the head of the output is stored.
 * @param {number} n
 */
function constantTrainer(n) {
  const at = 1024;
  const size = 9 + 8 + 4 * n + 4;
  const head = Buffer.alloc(21);
  head.write('NDL1');
  head.writeUInt32LE(1, 5); // one tensor (the codec byte before it is 0: f32)
  head.writeUInt32LE(n, 9);
  head.writeFloatLE(1, 13); // scale
  head.writeFloatLE(1, 17); // first value
  const input = Math.ceil((at + size) / 8) * 8;
  const pages = Math.ceil((input + size + 65_536) / 65_536);
  const vec = (/** @type {number[][]} */ items) => [...leb(items.length), ...items.flat()];
  const str = (/** @type {string} */ v) => [...leb(v.length), ...Buffer.from(v)];
  const section = (/** @type {number} */ id, /** @type {number[]} */ body) => [id, ...leb(body.length), ...body];
  const code = (/** @type {number[]} */ body) => [...leb(body.length + 2), 0, ...body, 0x0b];
  const [i32, i64] = [0x7f, 0x7e];
  return Buffer.from([
    ...[0, 0x61, 0x73, 0x6d, 1, 0, 0, 0],
    ...section(1, vec([[0x60, 1, i32, 1, i32], [0x60, 2, i32, i32, 1, i64]])),
    ...section(3, vec([[0], [1]])),
    ...section(5, vec([[1, ...leb(pages), ...leb(pages)]])),
    ...section(7, vec([[...str('memory'), 2, 0], [...str('nuee_alloc'), 0, 0], [...str('nuee_run'), 0, 1]])),
    ...section(10, vec([code([0x41, ...sleb(BigInt(input))]), code([0x42, ...sleb((BigInt(at) << 32n) | BigInt(size))])])),
    ...section(11, vec([[0, 0x41, ...sleb(BigInt(at)), 0x0b, ...leb(head.length), ...head]])),
  ]);
}

/** @type {Harness} */
let h;
test.beforeEach(() => {
  h = new Harness();
});
test.afterEach(async () => {
  await h.close();
});

test('DiLoCo demo hosted by a page, with a Firefox tab and a CLI worker', async () => {
  const host = await h.page(await h.browser('chromium'), 'chromium host');
  await host.goto(pageUrl('#/train'));
  // The demo lasts minutes by default; the calibrated budget is 10 rounds.
  expect(Number(await host.locator('#train-rounds').inputValue())).toBeGreaterThan(10);
  await host.locator('#train-rounds').fill('10');
  const rounds = 10;
  // Every delta a peer sends is recomputed and compared byte for byte.
  await host.locator('#train-verify').selectOption('full');
  // The page only coordinates: every delta comes from the Firefox tab or the CLI worker.
  await host.locator('#train-local').uncheck();
  await host.getByRole('button', { name: 'Start training' }).click();

  const field = host.locator('#share-link');
  await expect(field).toHaveValue(/#\/J\//, { timeout: 60_000 });
  const link = await field.inputValue();

  const worker = h.cli(['--json', 'join', '-', '--slots', '2'], { stdin: `${link}\n` });
  const tab = await h.page(await h.browser('firefox'), 'firefox');
  await tab.goto(pageUrl(link));
  await tab.getByRole('button', { name: 'Contribute' }).click();

  const accuracy = host.locator('.results .big-number');
  await expect(accuracy).toHaveText(/^Test accuracy: [\d.]+% on [\d,]+ digits/, { timeout: 5 * 60_000 });
  const pct = Number(/Test accuracy: ([\d.]+)%/.exec((await accuracy.textContent()) ?? '')?.[1]);
  expect(pct / 100).toBeGreaterThanOrEqual(MIN_ACCURACY);
  await expect(host.locator('.train-summary')).toHaveText(/^Training done: /);

  // One loss point per round; the curve's y grows downwards, so a lower loss has a larger y.
  const points = ((await host.locator('polyline.loss-line').getAttribute('points')) ?? '').trim().split(' ');
  expect(points).toHaveLength(rounds);
  const y = points.map((p) => Number(p.split(',')[1]));
  expect(y[y.length - 1], `loss curve ${points.join(' ')}`).toBeGreaterThan(/** @type {number} */ (y[0]));

  const stat = (/** @type {string} */ name) => host.locator('dl.stats dt', { hasText: new RegExp(`^${name}$`) }).locator('xpath=following-sibling::dd[1]');
  await expect(stat('Round')).toHaveText(`${rounds} / ${rounds}`);
  const verified = Number(((await stat('Verified').textContent()) ?? '0').replace(/,/g, ''));
  expect(verified, 'recomputed deltas').toBeGreaterThanOrEqual(1);
  await expect(stat('Mismatches')).toHaveText('0');
  await expect(stat('Banned')).toHaveText('0');

  // Both joiners trained: the CLI by its task events, the tab by its own counter.
  await worker.event('welcome', 1_000);
  expect(worker.events().filter((e) => e.event === 'task' && e.ok === true).length).toBeGreaterThan(0);
  const counter = (await tab.locator('.contributing .big-number').textContent()) ?? '';
  const n = Number(/^([\d,]+) tasks done/.exec(counter)?.[1]?.replace(/,/g, '') ?? '0');
  expect(n, `firefox: ${counter}`).toBeGreaterThan(0);
  h.checkPages();
});

test('a page takes the outputs of a model above 8 MiB', async () => {
  const n = 2_500_000; // 10 MB of f32 values
  const host = await h.page(await h.browser('chromium'), 'chromium host');
  // The web app only trains its demo: an empty page of the same origin drives the same worker.
  await host.route('**/empty.html', (r) => r.fulfill({ contentType: 'text/html', body: '<!doctype html><link rel="icon" href="data:,">' }));
  await host.goto(new URL('empty.html', services().web).href);
  const link = await host.evaluate(
    async ({ relay, module, init }) => {
      const bytes = (/** @type {string} */ b64) => Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const { Bridge } = await import(new URL('app/lib/bridge.js', document.baseURI).href);
      const { version } = await (await fetch('pkg/current.json')).json();
      const worker = new Worker(new URL(`app/worker/iroh-worker.js?v=${version}`, document.baseURI), { type: 'module' });
      const bridge = new Bridge(worker, async () => ({ ok: false, kind: 'unsupported', detail: 'the page only coordinates' }));
      const w = /** @type {any} */ (window);
      w.trainEvents = [];
      bridge.onEvent((/** @type {any} */ e) => {
        w.trainEvents.push({ type: e.type, accepted: e.accepted });
      });
      await bridge.call('start', { relay });
      const res = await bridge.call('host', {
        name: 'large-model',
        kind: 'trainWasm',
        module: bytes(module),
        inputs: [],
        verify: 'none',
        localSlots: 0,
        verifySlots: 0,
        train: { rounds: 1, innerSteps: 1, workers: 2, outerLr: 1, outerMomentum: 0, codec: 'f32', init: bytes(init) },
      });
      return res.link;
    },
    { relay: services().relay, module: constantTrainer(n).toString('base64'), init: zeros(n).toString('base64') },
  );
  const worker = h.cli(['--json', 'join', '-', '--slots', '1'], { stdin: `${link}\n` });
  await worker.event('welcome');
  const events = () => host.evaluate(() => /** @type {any} */ (window).trainEvents);
  await expect.poll(async () => (await events()).map((/** @type {any} */ e) => e.type), { timeout: 90_000 }).toContain('trainDone');
  // Both deltas entered the round.
  expect((await events()).find((/** @type {any} */ e) => e.type === 'trainRound')?.accepted).toBe(2);
  h.checkPages();
});
