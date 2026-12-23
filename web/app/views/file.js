// @ts-check
// File (#/F/…): fetch with its speed and time left, the verified badge, then one download per file.
/** @typedef {import('../main').ViewContext} ViewContext */
/** @typedef {import('../api').FetchedFiles} FetchedFiles */
import { h, setText, announce, download, icon } from '../lib/dom.js';
import { t } from '../i18n.js';
import { errorArea, progressBar } from '../lib/ui.js';
import { fmtBytes, fmtDuration, fmtNumber, shortHash } from '../lib/format.js';
import { Rate } from '../lib/rate.js';
import { fetchDirect } from '../lib/rtc.js';
import { MAX_TOTAL } from './run.js';

/** The figures are redrawn at most this often. */
const REDRAW_MS = 500;
/** Above this many seconds left through the relay, the direct connection is suggested. */
const LONG_S = 120;

/** @param {ViewContext} ctx */
export function render({ app, root, route }) {
  document.documentElement.dataset.area = 'file';
  const link = route.link ?? '';
  const errors = errorArea();
  const page = h('section', { class: 'page narrow', 'aria-labelledby': 'file-title' }, h('h1', { id: 'file-title', i18n: 'file.title' }), errors.el);
  root.append(page);
  let busy = false;
  let gone = false;

  app.bridge.call('parseLink', { link }).then(
    (info) => {
      if (info.kind !== 'file') {
        errors.showKey('err.link_kind');
        return;
      }
      const size = info.size ?? 0;
      const goText = h('span', { i18n: 'file.fetch' });
      const go = h('button', { type: 'button', class: 'btn primary' }, icon('download'), goText);
      const progress = progressBar('file.progress');
      progress.el.hidden = true;
      // Off by default, like every direct connection: both sides see each other's address.
      const direct = typeof RTCPeerConnection === 'function' ? h('input', { type: 'checkbox', id: 'file-direct', 'aria-describedby': 'file-direct-warn' }) : null;
      const choice = direct ? h('div', null, h('div', { class: 'check' }, direct, h('label', { for: 'file-direct', i18n: 'file.direct' })), h('p', { id: 'file-direct-warn', class: 'muted', i18n: 'file.direct.warn' })) : null;
      const way = h('p', { class: 'muted', role: 'status' });
      const faster = h('p', { class: 'muted', i18n: 'file.path.faster', props: { hidden: true } });
      const card = h(
        'div',
        { class: 'card' },
        h('p', { i18n: 'file.about', vars: { size: fmtBytes(size), n: info.providers.length } }),
        h('p', { class: 'muted', i18n: 'file.e2e' }),
        choice,
        progress.el,
        way,
        faster,
        go,
      );
      page.append(card);
      if (size > MAX_TOTAL) {
        errors.showKey('err.too_large');
        go.disabled = true;
        return;
      }
      go.addEventListener('click', () => {
        go.disabled = true;
        busy = true;
        errors.clear();
        progress.el.hidden = false;
        progress.set(0, size, 'file.progressText', { got: fmtBytes(0), total: fmtBytes(size) });
        const wanted = direct !== null && direct.checked;
        if (choice) choice.hidden = true;
        const rate = new Rate();
        let drawn = -REDRAW_MS;
        let relayed = false;
        /** @param {number} got @param {number} total */
        const onProgress = (got, total) => {
          const now = performance.now();
          if (now - drawn < REDRAW_MS && got < total) return;
          drawn = now;
          rate.add(now, got);
          const speed = rate.speed();
          const left = rate.left(total);
          const vars = { got: fmtBytes(got), total: fmtBytes(total) };
          if (speed && left !== null && got < total) progress.set(got, total, 'file.progressRate', { ...vars, speed: fmtBytes(speed), left: fmtDuration(left) });
          else progress.set(got, total, 'file.progressText', vars);
          if (relayed && !wanted && direct && left !== null && left > LONG_S) faster.hidden = false;
        };
        const fetchFiles = async () => {
          await app.node();
          if (wanted) {
            setText(way, 'file.path.connecting');
            const got = await fetchDirect(app.bridge, link, (n, total) => {
              if (way.dataset.i18n !== 'file.path.direct') setText(way, 'file.path.direct');
              onProgress(n, total);
            });
            if (got) return got;
          }
          setText(way, wanted ? 'file.path.fallback' : 'file.path.relay');
          relayed = true;
          return app.bridge.call('fetchFile', { link }, { onProgress });
        };
        fetchFiles()
          .then(
            (got) => {
              busy = false;
              if (gone) return;
              card.replaceChildren(...result(got));
              announce(t('file.verified'));
            },
            (e) => {
              busy = false;
              errors.show(e);
              way.replaceChildren();
              faster.hidden = true;
              if (choice) choice.hidden = false;
              go.disabled = false;
              setText(goText, 'file.retry');
            },
          );
      });
    },
    (e) => errors.show(e),
  );

  /** @param {FetchedFiles} got */
  function result(got) {
    return [
      h(
        'p',
        { class: 'badge ok' },
        icon('check'),
        // The drawn check replaces the glyph on screen; the text keeps it for copy and search.
        h('span', { class: 'glyph', 'aria-hidden': 'true', text: '✓ ' }),
        h('span', { i18n: 'file.verified' }),
      ),
      h('p', { class: 'muted mono', i18n: 'file.hash', vars: { hash: shortHash(got.hash) } }),
      h('p', { i18n: 'file.count', vars: { n: fmtNumber(got.files.length) } }),
      h(
        'ul',
        { class: 'files' },
        ...got.files.map((f) =>
          h(
            'li',
            { class: 'row' },
            h('span', { class: 'mono', text: f.name }),
            h('span', { class: 'size', text: fmtBytes(f.bytes.byteLength) }),
            h(
              'button',
              {
                type: 'button',
                class: 'btn secondary',
                'aria-label': `${t('file.download')} ${f.name}`,
                on: { click: () => download(new Blob([/** @type {BlobPart} */ (f.bytes)]), f.name.split('/').pop() || 'file') },
              },
              icon('download'),
              h('span', { i18n: 'file.download' }),
            ),
          ),
        ),
      ),
    ];
  }

  return {
    busy: () => busy,
    cleanup: () => {
      gone = true;
    },
  };
}
