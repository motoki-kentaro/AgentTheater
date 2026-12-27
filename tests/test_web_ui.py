"""The scripts of the page, run by Node.js without a browser."""
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

WEB_DIR = Path(__file__).resolve().parents[1] / 'web'

HTML = (WEB_DIR / 'index.html').read_text(encoding='utf-8')
CSS = (WEB_DIR / 'css' / 'base.css').read_text(encoding='utf-8') + '\n' + (WEB_DIR / 'css' / 'theater.css').read_text(encoding='utf-8')
JS = (WEB_DIR / 'js' / 'player.js').read_text(encoding='utf-8') + '\n' + (WEB_DIR / 'js' / 'theater.js').read_text(encoding='utf-8')

NODE_HARNESS = r'''
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const jsCode = fs.readFileSync(process.argv[2], 'utf8');

function makeClassList() {
  const set = new Set();
  return {
    add: (...xs) => xs.forEach(x => set.add(x)),
    remove: (...xs) => xs.forEach(x => set.delete(x)),
    contains: x => set.has(x),
  };
}

let activeEl = null;

function makeEl(tag, id = '') {
  const listeners = new Map();
  const children = [];
  const attrs = new Map();
  const styles = new Map();
  const el = {
    tagName: tag.toUpperCase(),
    id,
    hidden: false,
    disabled: false,
    checked: false,
    open: false,
    inert: false,
    controls: false,
    value: '',
    textContent: '',
    title: '',
    dataset: {},
    options: [
      { value: '0', disabled: false },
      { value: '1', disabled: false },
    ],
    classList: makeClassList(),
    style: {
      setProperty: (k, v) => styles.set(k, v),
      getPropertyValue: k => styles.get(k) || '',
    },
    children,
    scrollHeight: 100,
    clientHeight: 100,
    scrollTop: 0,
    currentTime: 0,
    duration: 2700,
    playbackRate: 1,
    paused: true,
    seeking: false,
    readyState: 4,
    error: null,
    played: { length: 0, start: () => 0, end: () => 0 },
    addEventListener(name, fn) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(fn);
    },
    dispatch(name, event = {}) {
      const ev = { target: el, preventDefault() {}, ...event };
      if (typeof el['on' + name] === 'function') el['on' + name](ev);
      for (const fn of (listeners.get(name) || [])) fn(ev);
    },
    append(...nodes) {
      for (const n of nodes) {
        if (typeof n === 'string') {
          children.push({ nodeType: 3, textContent: n });
        } else {
          n.parentNode = el;
          children.push(n);
        }
      }
      if (el.id === 'comments') el.scrollHeight += nodes.length * 120;
    },
    replaceChildren(...nodes) {
      children.length = 0;
      el.append(...nodes);
      if (el.id === 'comments') el.scrollHeight = Math.max(100, nodes.length * 120);
    },
    removeChild(node) {
      const idx = children.indexOf(node);
      if (idx >= 0) {
        children.splice(idx, 1);
        node.parentNode = null;
      }
    },
    remove() {
      if (el.parentNode) el.parentNode.removeChild(el);
    },
    setSelectionRange(a, b) { el.selectionStart = a; el.selectionEnd = b; },
    setAttribute(k, v) { attrs.set(k, String(v)); },
    getAttribute(k) { return attrs.get(k); },
    removeAttribute(k) { attrs.delete(k); },
    getBoundingClientRect() { return { left: 100, width: 1000, height: 600 }; },
    setPointerCapture() {},
    releasePointerCapture() {},
    focus() { activeEl = el; },
    cloneNode() { return el; },
    replaceWith() {},
    pause() { el.paused = true; },
    load() {},
    set innerHTML(_) { throw new Error('innerHTML must not be used'); },
  };
  return el;
}

const byId = new Map();
for (const [id, tag] of [
  ['appMain','main'], ['fileTrigger','button'], ['selectedFileName','span'],
  ['videoPane','div'], ['video','video'], ['videoOverlay','div'], ['videoOverlayText','p'],
  ['net','span'], ['phase','span'], ['status','span'], ['clock','output'],
  ['panel','section'], ['stage','div'], ['splitter','div'],
  ['commentPane','aside'], ['commentCount','span'], ['comments','div'], ['jumpLatest','button'],
  ['commentComposer','div'], ['commentStatusNote','p'], ['commentError','p'],
  ['commentInput','textarea'], ['commentHint','span'], ['commentCharCount','span'], ['commentSend','button'],
  ['joint','section'], ['track','select'], ['connMode','span'], ['liveControls','div'], ['side','input'],
  ['approveTargetBtn','button'], ['approvalStatus','span'], ['approvalModal','div'], ['approvalTargetUuid','code'],
  ['approvalConfirmCheck','input'], ['confirmApproveBtn','button'], ['cancelApproveBtn','button'], ['approvalModalClose','button'],
  ['begin','button'], ['stop','button'], ['mode','p'], ['error','div'], ['jointError','p'],
  ['debugPanel','details'], ['positions','div'], ['info','pre'], ['watch','a'],
  ['fileModal','div'], ['fileModalTitle','h2'], ['rescanBtn','button'], ['fileModalClose','button'],
  ['parentDirBtn','button'], ['dirBreadcrumbs','div'], ['fileFilter','input'], ['recursiveSearch','input'],
  ['thSortName','th'], ['sortName','button'], ['indSortName','span'],
  ['thSortDir','th'], ['sortDir','button'], ['indSortDir','span'],
  ['thSortMtime','th'], ['sortMtime','button'], ['indSortMtime','span'],
  ['thSortSize','th'], ['sortSize','button'], ['indSortSize','span'],
  ['modalError','p'], ['folderSection','div'],
  ['folderList','div'], ['fileListBody','tbody'], ['resultSummary','span'],
  ['prevPage','button'], ['pageInfo','span'], ['nextPage','button'],
  ['cancelSelect','button'], ['confirmSelect','button'],
]) {
  byId.set(id, makeEl(tag, id));
}
byId.get('track').value = '0';
byId.get('fileModal').hidden = true;
byId.get('approvalModal').hidden = true;
byId.get('debugPanel').open = false;
byId.get('comments').clientHeight = 300;
byId.get('comments').scrollHeight = 300;
activeEl = byId.get('fileTrigger');

let replaceCalls = 0;
const origReplace = byId.get('comments').replaceChildren.bind(byId.get('comments'));
byId.get('comments').replaceChildren = (...args) => { replaceCalls++; return origReplace(...args); };

let videoStyleTouched = 0;
const origVideoSetProp = byId.get('video').style.setProperty;
byId.get('video').style.setProperty = (...args) => { videoStyleTouched++; return origVideoSetProp(...args); };

let fetchCalls = [];
let sessionState = {
  session_id: 'a'.repeat(32),
  media_id: 'v_0123456789abcdef',
  media_name: 'テスト動画.mp4',
  media_dir: '',
  audio_tracks: 2,
  last: { current_time_ms: 600000, sequence_number: 1, playback_epoch: 0 },
  received: '2026-12-26T13:30:00.000+09:00',
  state: 'playing',
  watched: [[600000, 610000]],
  phase: '停止',
  generation: 0,
  live_limit_reached: false,
  can_live: true,
  approved_side: null,
  perception: null,
};

let browseResponses = [];
const defaultBrowse = (url) => {
  const u = new URL('http://127.0.0.1' + url);
  const dir = u.searchParams.get('dir') || '';
  const q = u.searchParams.get('q') || '';
  const rec = u.searchParams.get('recursive') === '1';
  const page = Number(u.searchParams.get('page') || '1');
  if (browseResponses.length) return browseResponses.shift();
  const items = rec
    ? [
        { name: '<img src=x onerror=alert(1)>.mp4', rel_dir: '', rel_path: '<img src=x onerror=alert(1)>.mp4', size: 4096, mtime_ms: 1700000200000 },
        { name: '日本語番組.mp4', rel_dir: 'アニメ', rel_path: 'アニメ/日本語番組.mp4', size: 8192, mtime_ms: 1700000100000 },
      ]
    : dir === 'アニメ'
      ? [{ name: '日本語番組.mp4', rel_dir: 'アニメ', rel_path: 'アニメ/日本語番組.mp4', size: 8192, mtime_ms: 1700000100000 }]
      : [{ name: 'テスト動画.mp4', rel_dir: '', rel_path: 'テスト動画.mp4', size: 2048, mtime_ms: 1700000300000 }];
  const filtered = q ? items.filter(i => i.name.toLowerCase().includes(q.toLowerCase())) : items;
  return {
    ok: true,
    json: async () => ({
      current_dir: dir,
      parent_dir: dir ? '' : null,
      breadcrumbs: dir ? [{ name: '公開ルート', rel_dir: '' }, { name: dir, rel_dir: dir }] : [{ name: '公開ルート', rel_dir: '' }],
      folders: dir ? [] : [{ name: 'アニメ', rel_dir: 'アニメ' }],
      items: filtered,
      total: filtered.length,
      page,
      page_size: 50,
      total_pages: 2,
      sort: u.searchParams.get('sort') || 'mtime',
      order: u.searchParams.get('order') || 'desc',
      truncated: false,
      skipped_dirs: 0,
    }),
  };
};

let selectShouldFail = false;
function flush() { return new Promise(r => setImmediate(r)); }
async function tick(n = 4) { for (let i = 0; i < n; i++) await flush(); }

const windowListeners = new Map();
const ctx = {
  console,
  URL,
  URLSearchParams,
  Date,
  Number,
  Math,
  AbortController,
  Uint8Array,
  Map,
  Set,
  crypto: require('node:crypto').webcrypto,
  location: { hash: '' },
  document: {
    get activeElement() { return activeEl; },
    getElementById: id => byId.get(id) || null,
    querySelector: () => null,
    createElement: tag => makeEl(tag),
    createTextNode: text => ({ nodeType: 3, textContent: text }),
  },
  addEventListener(name, fn) {
    if (!windowListeners.has(name)) windowListeners.set(name, []);
    windowListeners.get(name).push(fn);
  },
  dispatchWindow(name, ev = {}) {
    for (const fn of (windowListeners.get(name) || [])) fn({ preventDefault() {}, ...ev });
  },
  navigator: { sendBeacon() {} },
  performance: { now: () => 1000 },
  Option: function (text, value) { return { text, value }; },
  Blob: class {},
  AbortSignal: { timeout: () => undefined },
  setInterval: () => 1,
  setTimeout: (fn) => { fn(); return 1; },
  clearTimeout: () => {},
  fetch: async (path, opts) => {
    fetchCalls.push({ path, opts });
    if (path === '/health') return { ok: true, json: async () => ({ ok: true }) };
    if (path.startsWith('/api/media/browse?')) return defaultBrowse(path);
    if (path === '/api/media/select') {
      const body = JSON.parse(opts.body);
      if (selectShouldFail) {
        return { ok: false, status: 422, json: async () => ({ error: '再生非対応の動画ファイルです' }) };
      }
      return {
        ok: true,
        json: async () => {
          const picked = body.rel_path.split('/').pop();
          sessionState = { ...sessionState, media_name: picked,
            media_dir: body.rel_path.includes('/') ? body.rel_path.split('/').slice(0, -1).join('/') : '' };
          return {
            media_id: 'v_0123456789abcdef',
            name: picked,
            rel_dir: sessionState.media_dir,
            audio_tracks: 2,
            duration_ms: 2700000,
            video_codec: 'h264',
            audio_codecs: ['aac'],
          };
        },
      };
    }
    if (path === '/api/session') return { ok: true, json: async () => sessionState };
    if (path.endsWith('/playback')) return { ok: true, json: async () => sessionState };
    if (path === '/api/joint') {
      const body = JSON.parse(opts.body);
      if (body.action === 'start' && body.live) {
        sessionState = { ...sessionState, approved_side: body.side, phase: 'Muse 接続中', generation: 1,
          perception: { ...(sessionState.perception || {}), live: true, side: body.side, active: true,
            start: 600000, visual: 655000, audio: 655000, allowed_ranges: [], observed: [], comments: [] } };
      } else if (body.action === 'start' && !body.live) {
        sessionState = { ...sessionState, phase: 'モック稼働中', generation: 1,
          perception: { ...(sessionState.perception || {}), live: false, side: null, active: true,
            start: 600000, visual: 655000, audio: 655000, allowed_ranges: [[600000, 608000]],
            observed: [[600000, 610000]], eligible: 2, queued: 2, count: 1, acks: 1, lag: 1500, max_lag: 2000,
            comments: [] } };
      } else if (body.action === 'stop') {
        sessionState = { ...sessionState, phase: '停止',
          perception: { ...sessionState.perception, active: false } };
      }
      return { ok: true, json: async () => sessionState };
    }
    return { ok: false, status: 404, json: async () => ({ error: 'not found' }) };
  },
};
ctx.window = ctx;
vm.createContext(ctx);
vm.runInContext(jsCode, ctx);

(async () => {
  await tick();
  assert.equal(fetchCalls[0].path, '/health');
  assert.equal(fetchCalls.some(c => pathStarts(c, '/api/session')), false);
  assert.equal(byId.get('net').textContent, '接続済み');
  assert.equal(byId.get('selectedFileName').textContent, '動画ファイルを選択してください');
  assert.equal(byId.get('videoPane').dataset.videoState, 'empty');
  assert.equal(byId.get('video').controls, false);
  assert.equal(byId.get('begin').disabled, true);
  assert.equal(byId.get('connMode').textContent, 'モックモード');

  byId.get('fileTrigger').dispatch('click');
  await tick();
  assert.equal(byId.get('fileModal').hidden, false);
  assert.equal(byId.get('appMain').inert, true);
  assert.equal(activeEl, byId.get('fileFilter'));
  assert.equal(byId.get('fileListBody').children.length, 1);
  assert.equal(byId.get('parentDirBtn').disabled, true);

  byId.get('folderList').children[0].dispatch('click');
  await tick();
  assert.equal(byId.get('parentDirBtn').disabled, false);
  assert.equal(byId.get('fileListBody').children[0].children[0].textContent, '日本語番組.mp4');
  byId.get('parentDirBtn').dispatch('click');
  await tick();
  assert.equal(byId.get('parentDirBtn').disabled, true);

  byId.get('recursiveSearch').checked = true;
  byId.get('recursiveSearch').dispatch('change');
  await tick();
  assert.equal(byId.get('fileListBody').children.length, 2);
  const xssCell = byId.get('fileListBody').children[0].children[0];
  assert.equal(xssCell.textContent, '<img src=x onerror=alert(1)>.mp4');
  assert.equal(xssCell.children.length, 0);

  byId.get('fileFilter').value = '日本語';
  byId.get('fileFilter').dispatch('input');
  await tick();
  assert.equal(byId.get('fileListBody').children.length, 1);
  assert.equal(byId.get('fileListBody').children[0].children[0].textContent, '日本語番組.mp4');

  assert.equal(byId.get('thSortMtime').getAttribute('aria-sort'), 'descending');
  assert.equal(byId.get('indSortMtime').textContent, '▼');
  assert.equal(byId.get('thSortName').getAttribute('aria-sort'), 'none');
  byId.get('nextPage').disabled = false;
  byId.get('nextPage').dispatch('click');
  await tick();
  assert.equal(byId.get('pageInfo').textContent, '2 / 2');

  byId.get('sortMtime').dispatch('click');
  await tick();
  const lastBrowse1 = new URL('http://127.0.0.1' + fetchCalls.filter(c => pathStarts(c, '/api/media/browse')).at(-1).path);
  assert.equal(lastBrowse1.searchParams.get('sort'), 'mtime');
  assert.equal(lastBrowse1.searchParams.get('order'), 'asc');
  assert.equal(lastBrowse1.searchParams.get('page'), '1');
  assert.equal(byId.get('thSortMtime').getAttribute('aria-sort'), 'ascending');
  assert.equal(byId.get('indSortMtime').textContent, '▲');

  byId.get('sortName').dispatch('click');
  await tick();
  assert.equal(byId.get('thSortName').getAttribute('aria-sort'), 'ascending');
  assert.equal(byId.get('indSortName').textContent, '▲');
  assert.equal(byId.get('thSortMtime').getAttribute('aria-sort'), 'none');
  assert.equal(byId.get('indSortMtime').textContent, '');

  byId.get('sortDir').dispatch('click');
  await tick();
  assert.equal(byId.get('thSortDir').getAttribute('aria-sort'), 'ascending');
  assert.equal(byId.get('indSortDir').textContent, '▲');
  assert.equal(byId.get('thSortName').getAttribute('aria-sort'), 'none');

  byId.get('sortSize').dispatch('click');
  await tick();
  assert.equal(byId.get('thSortSize').getAttribute('aria-sort'), 'descending');
  assert.equal(byId.get('indSortSize').textContent, '▼');
  byId.get('sortSize').dispatch('click');
  await tick();
  assert.equal(byId.get('thSortSize').getAttribute('aria-sort'), 'ascending');
  assert.equal(byId.get('indSortSize').textContent, '▲');

  ctx.dispatchWindow('keydown', { key: 'Escape' });
  assert.equal(byId.get('fileModal').hidden, true);
  assert.equal(byId.get('appMain').inert, false);
  assert.equal(activeEl, byId.get('fileTrigger'));

  selectShouldFail = true;
  byId.get('fileTrigger').dispatch('click');
  await tick();
  byId.get('fileListBody').children[0].dispatch('dblclick');
  await tick();
  assert.equal(byId.get('fileModal').hidden, false);
  assert.match(byId.get('modalError').textContent, /再生非対応/);

  selectShouldFail = false;
  byId.get('fileListBody').children[0].dispatch('dblclick');
  await tick();
  assert.equal(byId.get('fileModal').hidden, true);
  assert.equal(byId.get('videoPane').dataset.videoState, 'loading');
  assert.equal(byId.get('video').controls, false);
  assert.equal(byId.get('begin').disabled, true);
  byId.get('video').dispatch('loadedmetadata');
  await tick();
  assert.equal(byId.get('videoPane').dataset.videoState, 'ready');
  assert.equal(byId.get('video').controls, true);
  assert.equal(byId.get('selectedFileName').textContent, '日本語番組.mp4');
  assert.equal(byId.get('begin').disabled, false);

  byId.get('video').paused = false;
  byId.get('fileTrigger').dispatch('click');
  await tick();
  assert.equal(byId.get('video').paused, false);
  ctx.dispatchWindow('keydown', { key: 'Escape' });
  assert.equal(byId.get('video').paused, false);

  const jointCalls0 = fetchCalls.filter(c => c.path === '/api/joint').length;
  await byId.get('begin').onclick();
  assert.equal(fetchCalls.filter(c => c.path === '/api/joint').length, jointCalls0 + 1);
  const mockSent = JSON.parse(fetchCalls.filter(c => c.path === '/api/joint').at(-1).opts.body);
  assert.equal(mockSent.live, false);
  assert.equal(mockSent.side, null);
  assert.equal(mockSent.approved, false);
  assert.equal(byId.get('fileTrigger').disabled, true);
  assert.equal(byId.get('side').disabled, true);

  assert.equal(byId.get('positions').children.length, 0);
  byId.get('debugPanel').open = true;
  byId.get('debugPanel').dispatch('toggle');
  assert.ok(byId.get('positions').children.length >= 10);
  byId.get('debugPanel').open = false;

  const commentsEl = byId.get('comments');
  sessionState.perception.comments = [
    { batch: 1, media_start_ms: 600000, media_end_ms: 612000, text: '1行目\r\n<script>alert(1)</script>\x07' },
    { batch: 2, media_start_ms: 615000, media_end_ms: 615000, text: '長いコメントテスト'.repeat(20) },
  ];
  ctx.showJoint();
  assert.equal(byId.get('commentCount').textContent, '2件');
  assert.equal(commentsEl.children[0].children[1].textContent, '1行目\n<script>alert(1)</script>');
  assert.equal(commentsEl.children[0].children[1].children.length, 0);
  assert.equal(commentsEl.scrollTop, commentsEl.scrollHeight);
  const beforeReplace = replaceCalls;
  ctx.showJoint();
  assert.equal(replaceCalls, beforeReplace);
  commentsEl.scrollTop = 10;
  commentsEl.dispatch('scroll');
  sessionState.perception.comments.push({ batch: 3, media_start_ms: 620000, media_end_ms: 628000, text: '3件目' });
  ctx.showJoint();
  assert.equal(commentsEl.scrollTop, 10);
  assert.equal(byId.get('jumpLatest').hidden, false);
  byId.get('jumpLatest').dispatch('click');
  assert.equal(commentsEl.scrollTop, commentsEl.scrollHeight);
  assert.equal(videoStyleTouched, 0);

  const splitter = byId.get('splitter');
  splitter.dispatch('pointerdown', { pointerId: 1, clientX: 700 });
  splitter.dispatch('pointermove', { pointerId: 1, clientX: 200 });
  assert.equal(byId.get('stage').style.getPropertyValue('--left-pct'), '50%');
  splitter.dispatch('pointermove', { pointerId: 1, clientX: 1500 });
  assert.equal(byId.get('stage').style.getPropertyValue('--left-pct'), '82%');
  splitter.dispatch('dblclick');
  assert.equal(byId.get('stage').style.getPropertyValue('--left-pct'), '72%');

  sessionState.perception.active = false;
  sessionState.phase = '停止';
  ctx.showJoint();
  assert.equal(byId.get('fileTrigger').disabled, false);
  assert.equal(byId.get('side').disabled, false);

  const beforeInvalid = fetchCalls.filter(c => c.path === '/api/joint').length;
  byId.get('side').value = '11111111-2222-4333-8444-55555555555A';
  byId.get('side').dispatch('input');
  assert.equal(byId.get('side').getAttribute('aria-invalid'), 'true');
  assert.equal(byId.get('begin').disabled, true);
  assert.equal(fetchCalls.filter(c => c.path === '/api/joint').length, beforeInvalid);

  const uuid = '11111111-2222-4333-8444-555555555555';
  sessionState.live_limit_reached = true;
  byId.get('side').value = uuid;
  byId.get('side').dispatch('input');
  assert.equal(byId.get('connMode').textContent, '実機送信不可');
  assert.equal(byId.get('begin').disabled, true);
  sessionState.live_limit_reached = false;
  byId.get('side').dispatch('input');
  assert.equal(byId.get('connMode').textContent, 'Muse（承認待ち）');
  assert.equal(byId.get('approveTargetBtn').hidden, false);
  assert.equal(byId.get('begin').disabled, true);
  await byId.get('begin').onclick();
  assert.equal(fetchCalls.filter(c => c.path === '/api/joint').length, beforeInvalid);

  byId.get('approveTargetBtn').dispatch('click');
  assert.equal(byId.get('approvalModal').hidden, false);
  assert.equal(byId.get('confirmApproveBtn').disabled, true);
  byId.get('approvalConfirmCheck').checked = true;
  byId.get('approvalConfirmCheck').dispatch('change');
  assert.equal(byId.get('confirmApproveBtn').disabled, false);
  byId.get('confirmApproveBtn').dispatch('click');
  assert.equal(byId.get('approvalModal').hidden, true);
  assert.equal(byId.get('connMode').textContent, 'Muse 承認済み（未開始）');
  assert.equal(byId.get('begin').disabled, false);
  assert.equal(fetchCalls.filter(c => c.path === '/api/joint').length, beforeInvalid);

  await byId.get('begin').onclick();
  const sent = JSON.parse(fetchCalls.filter(c => c.path === '/api/joint').at(-1).opts.body);
  assert.equal(sent.live, true);
  assert.equal(sent.side, uuid);
  assert.equal(sent.approved, true);
  assert.equal(byId.get('side').disabled, true);
  assert.equal(byId.get('fileTrigger').disabled, true);
  assert.equal(byId.get('commentComposer').hidden, true, 'legacy/unknown mode must hide comment composer');
  console.log('UI_DOM_OK');
})().catch(err => { console.error(err); process.exit(1); });

function pathStarts(c, p) { return typeof c.path === 'string' && c.path.startsWith(p); }
'''


class UI(unittest.TestCase):
    def test_html_and_css_requirements(self):
        self.assertNotIn('<form id="login">', HTML)
        self.assertNotIn('<strong>AgentTheater</strong>', HTML)
        self.assertIn('src="/assets/logo.png"', HTML)
        self.assertIn('alt="AgentTheater"', HTML)
        self.assertIn('class="brand-logo"', HTML)
        self.assertNotIn('id="key"', HTML)
        self.assertNotIn('id="live"', HTML)
        self.assertEqual(HTML.count('id="side"'), 1)
        self.assertIn('/css/base.css', HTML)
        self.assertIn('/css/theater.css', HTML)
        self.assertIn('/js/player.js', HTML)
        self.assertIn('/js/theater.js', HTML)
        self.assertIn('id="commentPane"', HTML)
        self.assertIn('<h2>コメント</h2>', HTML)
        self.assertIn('class="comments-body"', HTML)
        self.assertIn('id="commentComposer"', HTML)
        self.assertIn('id="commentInput"', HTML)
        self.assertIn('id="commentSend"', HTML)
        self.assertIn('id="commentCharCount"', HTML)
        self.assertIn('Ctrl+Enter', HTML)
        self.assertNotIn('maxlength=', HTML.split('id="commentComposer"', 1)[1].split('</div>', 1)[0])
        self.assertIn('.comments-body{', CSS)
        self.assertIn('.comment-card--user{', CSS)
        self.assertIn('.comment-card--muse{', CSS)
        self.assertIn('.comment-composer{', CSS)
        self.assertIn('id="fileTrigger"', HTML)
        self.assertIn('動画ファイルを選択してください', HTML)
        self.assertIn('id="fileModal"', HTML)
        self.assertIn('サブフォルダも探索する', HTML)
        self.assertNotIn('id="fileSort"', HTML)
        self.assertNotIn('id="fileOrder"', HTML)
        for token in (
            'id="thSortName"', 'id="thSortDir"', 'id="thSortMtime"', 'id="thSortSize"',
            'id="sortName"', 'id="sortDir"', 'id="sortMtime"', 'id="sortSize"',
            'aria-sort="descending"', '▼',
        ):
            self.assertIn(token, HTML)
        self.assertIn('id="rescanBtn"', HTML)
        self.assertIn('id="prevPage"', HTML)
        self.assertIn('id="nextPage"', HTML)
        self.assertIn('id="connMode"', HTML)
        self.assertIn('data-video-state="empty"', HTML)
        self.assertIn('<details id="debugPanel" class="debug-panel">', HTML)
        self.assertNotIn('<details id="debugPanel" class="debug-panel" open', HTML)
        self.assertIn('事前判定できない', HTML)
        before_debug = HTML.split('id="debugPanel"', 1)[0]
        for token in ('id="brandLogo"', 'id="net"', 'id="phase"', 'id="connMode"', 'id="side"', 'id="error"', 'id="jointError"'):
            self.assertIn(token, before_debug)
        inside_debug = HTML.split('id="debugPanel"', 1)[1]
        for token in ('id="positions"', 'id="info"', 'id="watch"'):
            self.assertIn(token, inside_debug)
        self.assertIn('--left-pct:72%', CSS)
        self.assertIn('object-fit:contain', CSS)
        self.assertIn('overflow-y:auto', CSS)
        self.assertIn('aria-invalid="true"', CSS)
        self.assertIn('.brand-logo{', CSS)
        self.assertIn('width:240px', CSS)
        self.assertIn('height:auto', CSS)
        self.assertIn('@media (max-width:1100px)', CSS)
        self.assertIn('@media (max-width:900px)', CSS)
        self.assertIsNone(re.search(r'z-index\s*:\s*-', CSS), 'negative z-index is forbidden')
        self.assertNotIn('innerHTML', JS)
        self.assertIn('function canStopRustJoint(', JS)
        self.assertIn('const canSend = visible && !commentSending && !isEmpty && !isOverLimit && !blockedReason;', JS)
        self.assertIn('commentRequestIds.delete(removed.request_id)', JS)

    def test_js_syntax_and_dom_behavior(self):
        if not shutil.which('node'):
            self.skipTest('node not available')
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp) / 'app.js'
            harness = Path(tmp) / 'test.js'
            bundle.write_text(JS, encoding='utf-8')
            harness.write_text(NODE_HARNESS, encoding='utf-8')
            check = subprocess.run(['node', '--check', str(bundle)], capture_output=True, text=True)
            self.assertEqual(check.returncode, 0, check.stderr)
            run = subprocess.run(['node', str(harness), str(bundle)], capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stdout + '\n' + run.stderr)
            self.assertIn('UI_DOM_OK', run.stdout)
