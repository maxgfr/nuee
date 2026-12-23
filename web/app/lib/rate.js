// @ts-check
// Speed and time left of a transfer, from what arrived during the last seconds.

/** Seconds of history the speed is computed on. */
const WINDOW_MS = 10_000;
/** Nothing is announced before this much time was measured. */
const SETTLE_MS = 1000;

export class Rate {
  constructor() {
    /** @type {Array<{ at: number, got: number }>} */
    this.marks = [];
  }

  /**
   * Records that `got` bytes had arrived at `at` (milliseconds, any origin). A smaller count
   * than before starts over: the transfer took another path.
   * @param {number} at @param {number} got
   */
  add(at, got) {
    const last = this.marks.at(-1);
    if (last && got < last.got) this.marks = [];
    this.marks.push({ at, got });
    // Keeps one mark older than the window, so that the speed covers all of it.
    while (this.marks.length > 2 && at - (this.marks[1]?.at ?? at) >= WINDOW_MS) this.marks.shift();
  }

  /** Bytes per second, or null while it is too early to tell. */
  speed() {
    const first = this.marks[0];
    const last = this.marks.at(-1);
    if (!first || !last || last.at - first.at < SETTLE_MS) return null;
    return ((last.got - first.got) * 1000) / (last.at - first.at);
  }

  /** Seconds left before `total` bytes, or null when nothing can be said. @param {number} total */
  left(total) {
    const speed = this.speed();
    const last = this.marks.at(-1);
    if (!speed || !last) return null;
    return Math.max(0, total - last.got) / speed;
  }
}
