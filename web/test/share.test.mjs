// @ts-check
// The share page: what is on screen is the share that "Stop" ends.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';

/** Enough of an element for the view: a tree, listeners, a dataset. */
class FakeNode extends EventTarget {
  /** @param {string} name @param {string} [text] */
  constructor(name, text = '') {
    super();
    this.nodeName = name;
    this.text = text;
    /** @type {FakeNode[]} */
    this.childNodes = [];
    /** @type {Record<string, string>} */
    this.dataset = {};
    this.className = '';
    this.disabled = false;
    this.classList = { add() {}, remove() {} };
  }
  /** @param {FakeNode} c */
  appendChild(c) {
    this.childNodes.push(c);
    return c;
  }
  /** @param {...FakeNode} list */
  append(...list) {
    this.childNodes.push(...list);
  }
  /** @param {...FakeNode} list */
  replaceChildren(...list) {
    this.childNodes = list;
  }
  /** @param {FakeNode} other */
  replaceWith(other) {
    this.replacedBy = other;
  }
  setAttribute() {}
  set textContent(/** @type {string} */ v) {
    this.childNodes = [new FakeNode('#text', v)];
  }
  /** Every node under this one, itself included. @returns {FakeNode[]} */
  all() {
    return [this, ...this.childNodes.flatMap((c) => c.all()), ...(this.replacedBy?.all() ?? [])];
  }
  /** The nearest button around the text `key`. @param {string} key */
  button(key) {
    const found = this.all().filter((n) => n.nodeName === 'button' && n.all().some((c) => c.dataset.i18n === key));
    assert.equal(found.length, 1, `one button says ${key}`);
    return /** @type {FakeNode} */ (found[0]);
  }
}

const fake = {
  documentElement: new FakeNode('html'),
  /** @param {string} tag */
  createElement: (tag) => new FakeNode(tag),
  /** @param {string} s */
  createTextNode: (s) => new FakeNode('#text', s),
  /** @param {string} _ns @param {string} tag */
  createElementNS: (_ns, tag) => new FakeNode(tag),
  getElementById: () => null,
  addEventListener() {},
  removeEventListener() {},
};
before(() => Object.assign(globalThis, { document: fake }));
after(() => Reflect.deleteProperty(globalThis, 'document'));

const settled = () => new Promise((resolve) => setTimeout(resolve, 20));

test('files dropped while a share starts do not start a second one', async () => {
  const { render } = await import('../app/views/share.js');
  /** @type {Array<(r: { session: number, link: string }) => void>} */
  const started = [];
  /** @type {number[]} */
  const stopped = [];
  const bridge = {
    /** @param {string} op @param {{ session: number }} args */
    async call(op, args) {
      if (op === 'share') return new Promise((resolve) => started.push(resolve));
      if (op === 'qrSvg') return '<svg/>';
      if (op === 'stop') stopped.push(args.session);
      return null;
    },
  };
  const root = new FakeNode('div');
  const app = { bridge, node: async () => {}, caps: { framed: false } };
  const view = render(/** @type {never} */ ({ app, root }));
  const drop = /** @type {FakeNode} */ (root.all().find((n) => n.className === 'drop'));
  /** @param {string} name */
  const dropFile = (name) => {
    const files = [new File(['x'], name)];
    drop.dispatchEvent(Object.assign(new Event('drop', { cancelable: true }), { dataTransfer: { files } }));
  };

  dropFile('a.txt');
  const go = root.button('share.start');
  assert.equal(go.disabled, false);
  go.dispatchEvent(new Event('click'));
  await settled();
  assert.equal(started.length, 1);

  dropFile('b.txt');
  // What a browser does with a click on a disabled button: nothing.
  if (!go.disabled) go.dispatchEvent(new Event('click'));
  await settled();
  started.forEach((resolve, i) => resolve({ session: i + 1, link: `https://example.invalid/#/F/${i}` }));
  await settled();

  root.button('share.stop').dispatchEvent(new Event('click'));
  await settled();
  assert.deepEqual(stopped, started.map((_, i) => i + 1), 'nothing is still shared');
  assert.equal(started.length, 1);
  assert.equal(view.busy?.(), false);
});
