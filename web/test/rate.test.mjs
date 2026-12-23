// @ts-check
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Rate } from '../app/lib/rate.js';
import { fmtDuration } from '../app/lib/format.js';

test('speed and time left follow the last seconds', () => {
  const r = new Rate();
  assert.equal(r.speed(), null);
  r.add(0, 0);
  assert.equal(r.left(1000), null, 'one mark says nothing');
  r.add(500, 24_000);
  assert.equal(r.speed(), null, 'half a second is too short');
  r.add(2000, 96_000);
  assert.equal(r.speed(), 48_000);
  assert.equal(r.left(96_000 + 480_000), 10);
  // Ten times faster from there: after the window, the old speed is forgotten.
  for (let s = 3; s <= 14; s += 1) r.add(s * 1000, 96_000 + (s - 2) * 480_000);
  assert.equal(r.speed(), 480_000);
});

test('a stalled transfer has no time left to announce', () => {
  const r = new Rate();
  for (let s = 0; s <= 12; s += 1) r.add(s * 1000, 5000);
  assert.equal(r.speed(), 0);
  assert.equal(r.left(10_000), null);
});

test('falling back to another path starts over', () => {
  const r = new Rate();
  r.add(0, 0);
  r.add(4000, 4_000_000);
  r.add(5000, 1000);
  assert.equal(r.speed(), null);
  r.add(7000, 97_000);
  assert.equal(r.speed(), 48_000);
});

test('durations read like a person says them', () => {
  assert.equal(fmtDuration(0), '1 s');
  assert.equal(fmtDuration(41.2), '42 s');
  assert.equal(fmtDuration(59.5), '1 min');
  assert.equal(fmtDuration(90), '2 min');
  assert.equal(fmtDuration(3600), '1 h');
  assert.equal(fmtDuration(256e6 / 48e3), '1 h 29 min');
  assert.equal(fmtDuration(3600 * 30), '30 h');
});
