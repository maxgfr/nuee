// The loader of a named site (web/loader), run whole against stand-ins for the browser and for
// the machines that keep the site.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const source = readFileSync(new URL('../loader/nuee-loader.js', import.meta.url), 'utf8');

/** The Cache API as far as the loader uses it. */
class Caches {
  /** @type {Map<string, Map<string, Response>>} */
  all = new Map();
  /** @param {string} name */
  async open(name) {
    const held = this.all.get(name) ?? new Map();
    this.all.set(name, held);
    return {
      put: async (/** @type {string} */ url, /** @type {Response} */ res) => void held.set(url, res),
      match: async (/** @type {string} */ url) => held.get(url)?.clone(),
      keys: async () => [...held.keys()].map((url) => ({ url })),
    };
  }
  async keys() {
    return [...this.all.keys()];
  }
  /** @param {string} name */
  async delete(name) {
    return this.all.delete(name);
  }
}

/** One visit to the loader at `scope`, when the group keeps `text` as the page, and other files by
 * name, each holding its own name. Returns the page shown.
 * @param {Caches} caches
 * @param {string} scope
 * @param {string} text
 * @param {string[]} [others] */
async function visit(caches, scope, text, others = []) {
  const hash = Buffer.from(text).toString('hex');
  /** @type {Record<string, (args: any) => object>} */
  const ops = {
    parseLink: ({ link }) => (link === 'name' ? {} : { hash, size: text.length }),
    start: () => ({}),
    resolveName: () => ({ link: 'content' }),
    fetchSite: () => ({
      hash,
      files: [['index.html', text], ...others.map((name) => [name, name])].map(([name, content]) => ({
        name: `site/${name}`,
        bytes: new TextEncoder().encode(content),
      })),
    }),
  };
  class Worker {
    /** @type {(e: { data: object }) => void} */
    onmessage = () => {};
    postMessage(/** @type {{ id: number, op: string, args: object }} */ { id, op, args }) {
      queueMicrotask(() => this.onmessage({ data: { id, ok: true, value: ops[op](args) } }));
    }
    terminate() {}
  }
  const settled = Promise.withResolvers();
  const localStorage = {
    getItem: () => null,
    setItem: (/** @type {string} */ key) => settled.resolve(key.split(':')[0]),
  };
  const code = source
    .replace('"__NUEE_LINK__"', '"name"')
    .replace('"__NUEE_BASE__"', '"https://example.org/nuee/"')
    .replace('import.meta.url', JSON.stringify(`${scope}nuee-loader.js`));
  const serviceWorker = { register: async () => {}, ready: Promise.resolve(), controller: {} };
  const globals = {
    caches,
    localStorage,
    Worker,
    window: { caches },
    navigator: { serviceWorker },
    document: { getElementById: () => null },
    location: { reload() {} },
    // The limit on a first visit must not keep the tests waiting.
    setTimeout: (/** @type {() => void} */ f, /** @type {number} */ ms) => setTimeout(f, ms).unref(),
    fetch: async () => new Response('{"version":"1"}'),
  };
  new Function(...Object.keys(globals), code)(...Object.values(globals));
  assert.equal(await settled.promise, 'nuee-last-check', 'the check failed');
  return shown(caches, scope);
}

/** The page nuee-sw.js would serve at `scope`. */
async function shown(/** @type {Caches} */ caches, /** @type {string} */ scope) {
  const pointer = await (await caches.open('nuee-meta')).match(`${scope}nuee-current`);
  const page = await (await caches.open((await pointer?.json()).cache)).match(`${scope}index.html`);
  return (await page?.text())?.replace(/<script.*/, '');
}

const BLOG = 'https://me.example.org/blog/';
const DOCS = 'https://me.example.org/docs/';

test('two sites on one host keep each their own copy', async () => {
  const caches = new Caches();
  assert.equal(await visit(caches, BLOG, 'blog 1'), 'blog 1');
  for (const version of ['docs 1', 'docs 2', 'docs 3']) {
    assert.equal(await visit(caches, DOCS, version), version);
  }
  assert.equal(await shown(caches, BLOG), 'blog 1');
  // The version in use and the one before it, which a tab may still read.
  assert.equal([...caches.all.keys()].filter((name) => name.endsWith('@/docs/')).length, 2);
});

test('a copy that is gone is fetched again', async () => {
  const caches = new Caches();
  await visit(caches, BLOG, 'blog 1');
  for (const name of [...caches.all.keys()]) if (name.startsWith('nuee-site-')) caches.all.delete(name);
  assert.equal(await visit(caches, BLOG, 'blog 1'), 'blog 1');
});

test('a copy kept by an earlier loader still counts', async () => {
  const caches = new Caches();
  const hash = Buffer.from('blog 1').toString('hex');
  const old = `nuee-site-${hash}`;
  await (await caches.open(old)).put(`${BLOG}index.html`, new Response('blog 1'));
  await (await caches.open('nuee-meta')).put(`${BLOG}nuee-current`, new Response(JSON.stringify({ cache: old, hash })));
  assert.equal(await visit(caches, BLOG, 'blog 1'), 'blog 1');
  assert.deepEqual((await caches.keys()).filter((n) => n.startsWith('nuee-site-')), [old]);
});

test('every file keeps its own address, whatever its name holds', async () => {
  const caches = new Caches();
  // The address a page of the site uses for each file.
  const addresses = {
    'a b.txt': 'a%20b.txt',
    'a%20b.txt': 'a%2520b.txt',
    'why?.txt': 'why%3F.txt',
    'c#/1.txt': 'c%23/1.txt',
    'note:1.txt': './note:1.txt',
    'back\\slash.txt': 'back%5Cslash.txt',
    'tab\t.txt': 'tab%09.txt',
    'pages/été, 1+1.txt': 'pages/été,%201+1.txt',
  };
  await visit(caches, BLOG, 'blog 1', Object.keys(addresses));
  const pointer = await (await caches.open('nuee-meta')).match(`${BLOG}nuee-current`);
  const site = await caches.open((await pointer?.json()).cache);
  for (const [name, address] of Object.entries(addresses)) {
    assert.equal(await (await site.match(new URL(address, BLOG).href))?.text(), name, address);
  }
});
