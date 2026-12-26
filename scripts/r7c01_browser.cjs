'use strict';
const assert = require('node:assert/strict');
const { chromium } = require('playwright');

const baseUrl = process.argv[2];
const UUID_A = '00000000-0000-4000-8000-000000000002';
const UUID_B = '00000000-0000-4000-8000-000000000003';

const VALID_CAPS_MUSE = {
  protocol: 'agenttheater/1',
  joint_available: true,
  adapters: { mock: true, muse: true },
  commentary_modes: ['lively', 'natural', 'reserved'],
  commentary_styles: ['per_scene', 'running'],
  kinds: ['recording', 'disc', 'download', 'other'],
  limits: {
    viewing_id: 120,
    title: 120,
    episode: 40,
    genre: 40,
    request_bytes: 4096,
    comments: 500,
    comment_chars: 1000,
  },
};

const VALID_CAPS_MOCK_ONLY = {
  ...VALID_CAPS_MUSE,
  adapters: { mock: true, muse: false },
};

async function installLiveInterceptor(page, record) {
  await page.route('**/api/joint', async route => {
    const req = route.request();
    if (req.method() !== 'POST') return route.continue();
    let body = {};
    try { body = JSON.parse(req.postData() || '{}'); } catch (_) {}
    record.push(body);
    if (body.live === true) {
      // Block all live Muse start requests inside the browser.
      return route.abort('blockedbyclient');
    }
    return route.continue();
  });
}

async function openReadyVideo(page, { skipNetCheck = false } = {}) {
  await page.goto(baseUrl);
  if (!skipNetCheck) {
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  }
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row');
  await page.dblclick('.file-row');
  await page.waitForFunction(() => v.readyState >= 2 && document.getElementById('videoPane').dataset.videoState === 'ready');
  await page.evaluate(() => v.play());
  await page.waitForFunction(() => !v.paused);
}

async function assertVideoStillPlays(page) {
  const t0 = await page.evaluate(() => v.currentTime);
  await page.waitForFunction(prev => v.currentTime > prev + 0.25, t0, { timeout: 6000 });
}

async function forceStartClick(page) {
  await page.evaluate(() => {
    const btn = document.getElementById('begin');
    if (btn && typeof btn.onclick === 'function') btn.onclick();
  });
  await page.waitForTimeout(150);
}

async function approveViaModal(page, expectedUuid) {
  await page.waitForFunction(() => !document.getElementById('approveTargetBtn').hidden && !document.getElementById('approveTargetBtn').disabled);
  await page.click('#approveTargetBtn');
  await page.waitForSelector('#approvalModal:not([hidden])');
  assert.equal((await page.textContent('#approvalTargetUuid')).trim(), expectedUuid);
  assert.equal(await page.isDisabled('#confirmApproveBtn'), true);
  await page.check('#approvalConfirmCheck');
  assert.equal(await page.isDisabled('#confirmApproveBtn'), false);
  await page.click('#confirmApproveBtn');
  await page.waitForFunction(() => document.getElementById('approvalModal').hidden);
}

async function withPage(browser, fn) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  const page = await context.newPage();
  page.setDefaultTimeout(10000);
  const errors = [];
  page.on('pageerror', e => errors.push('pageerror: ' + e.message));
  try {
    await fn(page);
    assert.deepEqual(errors, [], 'unexpected pageerrors: ' + errors.join('\n'));
  } finally {
    await context.close();
  }
}

async function run() {
  const browser = await chromium.launch({
    headless: true,
    args: ['--autoplay-policy=no-user-gesture-required'],
  });
  try {
    // Scenario 1 & 2: HTTP 200 (Muse enabled) unapproved -> blocked; approved -> allowed (intercepted)
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route =>
        route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(VALID_CAPS_MUSE) }));
      await openReadyVideo(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
      assert.equal(await page.isDisabled('#begin'), true, 'unapproved must keep #begin disabled');
      await forceStartClick(page);
      assert.equal(posts.length, 0, 'forced start without approval must not POST /api/joint');

      await approveViaModal(page, UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 承認済み（未開始）');
      assert.equal(await page.isDisabled('#begin'), false);
      await page.click('#begin');
      await page.waitForTimeout(200);
      assert.equal(posts.length, 1);
      assert.equal(posts[0].live, true);
      assert.equal(posts[0].side, UUID_A);
      assert.equal(posts[0].approved, true);
      console.log('PASS S1+S2: HTTP 200 unapproved blocked / approved emits approved:true');
    });

    // Scenario 3: HTTP 503 -> video plays, Muse & Mock start blocked, no POST
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route =>
        route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ error: 'unavailable' }) }));
      await openReadyVideo(page);
      await assertVideoStillPlays(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === '機能未確認（開始不可）');
      assert.match(await page.textContent('#jointError'), /HTTP 503/);
      assert.equal(await page.isDisabled('#begin'), true);
      assert.equal(await page.isVisible('#approveTargetBtn'), false);
      await forceStartClick(page);
      assert.equal(posts.length, 0, 'HTTP 503 must never emit POST /api/joint');
      console.log('PASS S3: HTTP 503 blocks Muse start & preserves video playback');
    });

    // Scenario 4: Network abort -> video plays, Muse start blocked, no POST
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route => route.abort('failed'));
      await openReadyVideo(page);
      await assertVideoStillPlays(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === '機能未確認（開始不可）');
      assert.ok((await page.textContent('#jointError')).length > 0);
      assert.equal(await page.isDisabled('#begin'), true);
      assert.equal(await page.isVisible('#approveTargetBtn'), false);
      await forceStartClick(page);
      assert.equal(posts.length, 0, 'network failure must never emit POST /api/joint');
      console.log('PASS S4: Network failure blocks Muse start & preserves video playback');
    });

    // Scenario 5: Capabilities loading (delayed response) -> blocked until resolved, then still needs approval
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      let releaseCaps;
      const capsReady = new Promise(resolve => { releaseCaps = resolve; });
      await page.route('**/api/joint/capabilities', async route => {
        await capsReady;
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(VALID_CAPS_MUSE) });
      });
      await openReadyVideo(page);
      await assertVideoStillPlays(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === '機能確認中');
      assert.equal(await page.isDisabled('#begin'), true);
      assert.equal(await page.isVisible('#approveTargetBtn'), false);
      await forceStartClick(page);
      assert.equal(posts.length, 0, 'loading state must never emit POST /api/joint');

      releaseCaps();
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
      assert.equal(await page.isDisabled('#begin'), true, 'delayed 200 still requires explicit approval');
      await forceStartClick(page);
      assert.equal(posts.length, 0);
      console.log('PASS S5: Loading state blocks start & delayed 200 requires approval');
    });

    // Scenario 6: Malformed capabilities payloads (invalid JSON, {}, wrong protocol, non-boolean muse)
    const badPayloads = [
      ['invalid-json', 'text/plain', '{not json'],
      ['empty-object', 'application/json', JSON.stringify({})],
      ['wrong-protocol', 'application/json', JSON.stringify({ ...VALID_CAPS_MUSE, protocol: 'other/9' })],
      ['non-boolean-muse', 'application/json', JSON.stringify({ ...VALID_CAPS_MUSE, adapters: { mock: true, muse: 'yes' } })],
    ];
    for (const [label, contentType, body] of badPayloads) {
      await withPage(browser, async page => {
        const posts = [];
        await installLiveInterceptor(page, posts);
        await page.route('**/api/joint/capabilities', route =>
          route.fulfill({ status: 200, contentType, body }));
        await openReadyVideo(page);
        await page.fill('#side', UUID_A);
        await page.waitForFunction(() => document.getElementById('connMode').textContent === '機能未確認（開始不可）');
        assert.equal(await page.isDisabled('#begin'), true, label + ' must keep #begin disabled');
        assert.equal(await page.isVisible('#approveTargetBtn'), false, label + ' must hide approve button');
        assert.ok((await page.textContent('#jointError')).length > 0, label + ' must show error');
        await forceStartClick(page);
        assert.equal(posts.length, 0, label + ' must never emit POST /api/joint');
      });
    }
    console.log('PASS S6: Malformed capabilities responses (4 variants) block start');

    // Scenario 7: Recovery from 503 -> 200 auto-recovers and permits normal explicit approval flow
    await withPage(browser, async page => {
      const posts = [];
      let failCaps = true;
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route => {
        if (failCaps) {
          return route.fulfill({ status: 503, contentType: 'application/json', body: JSON.stringify({ error: 'down' }) });
        }
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(VALID_CAPS_MUSE) });
      });
      await openReadyVideo(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === '機能未確認（開始不可）');
      assert.equal(await page.isDisabled('#begin'), true);

      failCaps = false;
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）', { timeout: 6000 });
      assert.equal(await page.textContent('#jointError'), '');
      assert.equal(await page.isDisabled('#begin'), true, 'recovery must still require explicit approval');
      await forceStartClick(page);
      assert.equal(posts.length, 0);

      await approveViaModal(page, UUID_A);
      await page.waitForFunction(() => !document.getElementById('begin').disabled);
      await page.click('#begin');
      await page.waitForTimeout(200);
      assert.equal(posts.length, 1);
      assert.equal(posts[0].live, true);
      assert.equal(posts[0].side, UUID_A);
      assert.equal(posts[0].approved, true);
      console.log('PASS S7: Recovery 503 -> 200 allows normal approval flow');
    });

    // Scenario 8 & 9: UUID change & session change revoke prior approval
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route =>
        route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(VALID_CAPS_MUSE) }));
      await openReadyVideo(page);
      await page.fill('#side', UUID_A);
      await approveViaModal(page, UUID_A);
      await page.waitForFunction(() => !document.getElementById('begin').disabled);

      // UUID change -> approval revoked
      await page.fill('#side', UUID_B);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
      assert.equal(await page.isDisabled('#begin'), true);
      await forceStartClick(page);
      assert.equal(posts.length, 0);

      // Re-approve UUID_B, then switch session -> approval revoked
      await approveViaModal(page, UUID_B);
      await page.waitForFunction(() => !document.getElementById('begin').disabled);
      await page.click('#fileTrigger');
      await page.waitForSelector('.file-row');
      await page.dblclick('.file-row');
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
      assert.equal(await page.isDisabled('#begin'), true);
      await forceStartClick(page);
      assert.equal(posts.length, 0);
      console.log('PASS S8+S9: UUID change and session change require re-approval');
    });

    // Scenario 10: HTTP 404 (Python compatibility) -> Mock works without modal; Muse requires explicit approval
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route =>
        route.fulfill({ status: 404, contentType: 'application/json', body: JSON.stringify({ error: 'not found' }) }));
      await openReadyVideo(page);

      // Mock works with empty UUID without modal
      await page.waitForFunction(() => !document.getElementById('begin').disabled);
      assert.equal(await page.isDisabled('#begin'), false);
      await page.click('#begin');
      await page.waitForTimeout(200);
      assert.equal(posts.length, 1);
      assert.equal(posts[0].live, false);
      assert.equal(posts[0].approved, false);

      await page.click('#stop');
      await page.waitForFunction(() => document.getElementById('phase').textContent === '停止');

      // Valid UUID in 404 legacy mode requires explicit modal approval
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
      assert.equal(await page.isDisabled('#begin'), true);
      await forceStartClick(page);
      assert.equal(posts.length, 2, 'unapproved legacy Muse must not POST /api/joint');
      assert.equal(posts.filter(p => p.action === 'start').length, 1);

      await approveViaModal(page, UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 承認済み（未開始）');
      assert.equal(await page.isDisabled('#begin'), false);
      await page.click('#begin');
      await page.waitForTimeout(200);
      assert.equal(posts.length, 3);
      assert.equal(posts[2].live, true);
      assert.equal(posts[2].side, UUID_A);
      assert.equal(posts[2].approved, true);
      console.log('PASS S10: HTTP 404 legacy Mock OK & Muse requires explicit approval');
    });

    // Scenario 11: HTTP 200 Mock-only server (adapters.muse=false) blocks Muse start
    await withPage(browser, async page => {
      const posts = [];
      await installLiveInterceptor(page, posts);
      await page.route('**/api/joint/capabilities', route =>
        route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(VALID_CAPS_MOCK_ONLY) }));
      await openReadyVideo(page);
      await page.fill('#side', UUID_A);
      await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 無効（Mockのみ）');
      assert.equal(await page.isDisabled('#begin'), true);
      assert.equal(await page.isVisible('#approveTargetBtn'), false);
      await forceStartClick(page);
      assert.equal(posts.length, 0);
      console.log('PASS S11: HTTP 200 Mock-only server blocks Muse start');
    });

    console.log('ALL R7C-01 BROWSER REGRESSION SCENARIOS PASSED');
  } finally {
    await browser.close();
  }
}

run().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
