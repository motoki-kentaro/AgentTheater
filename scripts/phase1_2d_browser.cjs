'use strict';
const assert = require('node:assert/strict');
const { chromium } = require('playwright');

const baseUrl = process.argv[2];
const UUID_A = '00000000-0000-4000-8000-000000000002';
const UUID_B = '00000000-0000-4000-8000-000000000003';

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

async function openVideo(page, nameSubstring) {
  const prevSid = await page.evaluate(() => (typeof s !== 'undefined' && s ? s.session_id : null));
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row');
  if (nameSubstring) {
    await page.dblclick(`.file-row:has-text("${nameSubstring}")`);
  } else {
    await page.dblclick('.file-row');
  }
  await page.waitForFunction(
    prev => typeof s !== 'undefined' && s && s.session_id !== prev && v.readyState >= 2 && document.getElementById('videoPane').dataset.videoState === 'ready',
    prevSid
  );
  await page.evaluate(() => v.play());
  await page.waitForFunction(() => !v.paused && s && ['playing', 'pause'].includes(s.view.state));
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

async function withPage(browser, viewport, fn) {
  const context = await browser.newContext({ viewport });
  const page = await context.newPage();
  page.setDefaultTimeout(12000);
  const errors = [];
  page.on('pageerror', e => errors.push('pageerror: ' + e.message));
  try {
    await fn(page);
    assert.deepEqual(errors, [], 'unexpected pageerrors: ' + errors.join('\n'));
  } finally {
    await context.close();
  }
}

async function scenarioR7A02(browser) {
  await withPage(browser, { width: 1280, height: 800 }, async page => {
    const jointPosts = [];
    page.on('request', req => {
      if (req.url().endsWith('/api/joint') && req.method() === 'POST') {
        jointPosts.push(JSON.parse(req.postData() || '{}'));
      }
    });

    await page.goto(baseUrl);
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
    await openVideo(page);
    const sid0 = await page.evaluate(() => s.session_id);

    // 1. Mock start -> explicit stop -> restart on SAME video (no re-selection)
    await page.waitForFunction(() => !document.getElementById('begin').disabled);
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中');
    await page.click('#stop');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');
    await page.waitForFunction(() => !document.getElementById('begin').disabled);
    assert.equal(await page.evaluate(() => s.session_id), sid0);

    // Play / pause / seek must NOT auto-restart
    await page.evaluate(() => v.pause());
    await page.waitForTimeout(200);
    await page.evaluate(() => { v.currentTime = 4; v.play(); });
    await page.waitForTimeout(300);
    assert.equal(await page.textContent('#phase'), '共同鑑賞停止');
    assert.equal(jointPosts.filter(p => p.action === 'start').length, 1);

    // Explicit restart on same session succeeds
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中');
    await page.click('#stop');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');

    // 2. SafeStop blocks start and is distinct from explicit stop; clearing does not auto-resume
    await page.evaluate(() => fetch('/__scenario/safestop', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ on: true }) }));
    await page.waitForFunction(() => document.getElementById('connMode').textContent === '安全停止（高負荷）');
    assert.equal(await page.isDisabled('#begin'), true);
    await page.evaluate(() => document.getElementById('begin').onclick?.());
    await page.waitForTimeout(150);
    assert.equal(jointPosts.filter(p => p.action === 'start').length, 2);

    await page.evaluate(() => fetch('/__scenario/safestop', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ on: false }) }));
    await page.waitForFunction(() => !document.getElementById('begin').disabled);
    assert.equal(await page.textContent('#phase'), '共同鑑賞停止');

    // 3. New video session for Muse explicit stop -> re-approval -> same-session restart
    await openVideo(page);
    const sidMuse = await page.evaluate(() => s.session_id);
    assert.notEqual(sidMuse, sid0);
    await page.fill('#side', UUID_A);
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
    assert.equal(await page.isDisabled('#begin'), true);
    await approveViaModal(page, UUID_A);
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 承認済み（未開始）');
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 接続中');
    const firstMuseStart = jointPosts.at(-1);
    assert.equal(firstMuseStart.live, true);
    assert.equal(firstMuseStart.approved, true);
    assert.equal(firstMuseStart.side, UUID_A);
    assert.equal(firstMuseStart.session_id, sidMuse);

    // Explicit stop must clear old approval and require re-approval on the SAME video
    await page.click('#stop');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
    assert.equal(await page.isDisabled('#begin'), true, 'old approval must not survive explicit stop');
    assert.equal(await page.isDisabled('#side'), true, 'fixedSide stays locked within session');
    assert.equal(await page.isDisabled('#approveTargetBtn'), false, 're-approval must be available on same video');

    // Forced click without re-approval sends nothing
    const beforeForced = jointPosts.length;
    await page.evaluate(() => document.getElementById('begin').onclick?.());
    await page.waitForTimeout(150);
    assert.equal(jointPosts.length, beforeForced);

    // Seek/play/pause after explicit stop must not auto-resume
    await page.evaluate(() => { v.currentTime = 2; v.play(); });
    await page.waitForTimeout(300);
    assert.equal(await page.textContent('#phase'), '共同鑑賞停止');
    assert.equal(await page.textContent('#connMode'), 'Muse（承認待ち）');

    // Re-approve on SAME session -> restart succeeds
    await approveViaModal(page, UUID_A);
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 承認済み（未開始）');
    assert.equal(await page.isDisabled('#begin'), false);
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 接続中');
    const secondMuseStart = jointPosts.at(-1);
    assert.equal(secondMuseStart.session_id, sidMuse);
    assert.equal(secondMuseStart.live, true);
    assert.equal(secondMuseStart.approved, true);
    assert.equal(secondMuseStart.side, UUID_A);

    // 4. Unknown quarantine still blocks restart on retired session even after release
    await page.evaluate(() => fetch('/__scenario/delivery_unknown', { method: 'POST' }));
    await page.waitForFunction(() => document.getElementById('phase').textContent === '配送不明');
    await page.waitForSelector('#quarantineBox:not([hidden])');
    assert.equal(await page.isDisabled('#begin'), true);
    assert.equal(await page.isVisible('#approveTargetBtn'), false);
    await page.check('#releaseAckCheck');
    await page.click('#releaseQuarantineBtn');
    await page.waitForFunction(() => document.getElementById('jointError').textContent.includes('隔離を解除しました'));
    assert.equal(await page.isDisabled('#begin'), true, 'retired session must stay blocked after release');
    assert.equal(await page.isVisible('#approveTargetBtn'), false);
    console.log('PASS R7A-02: Explicit stop same-session restart, re-approval, SafeStop, and quarantine safety');
  });
}

async function scenarioR7B08(browser) {
  await withPage(browser, { width: 1280, height: 800 }, async page => {
    const reqs = [];
    await page.route('**/api/joint/targets/*', async route => {
      const uuid = route.request().url().split('/').pop();
      const gate = deferred();
      reqs.push({ uuid, gate, route });
      const action = await gate.promise;
      if (action.kind === 'ok') {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify(action.body),
        });
      } else {
        await route.fulfill({
          status: action.status || 500,
          contentType: 'application/json',
          body: JSON.stringify({ error: action.error || 'boom' }),
        });
      }
    });

    const openBody = uuid => ({ target: uuid, state: 'open', quarantine: null, releasable: false, journal_usable: true });
    const quarBody = uuid => ({
      target: uuid, state: 'quarantined', releasable: true, journal_usable: true,
      quarantine: { batch_id: 'stale-b1', session_id: 's', kinds: ['PERCEPTION_BATCH'], started_at: '2026-12-27T00:00:00Z', may_have_arrived: true, wait_ms: 0 },
    });

    await page.goto(baseUrl);
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
    await openVideo(page);

    // Case 1 & 2 & 3: A pending -> switch to B (B pending) -> A fails (finally runs) -> B stays busy -> A succeeds quarantined (discarded) -> B resolves open
    await page.fill('#side', UUID_A);
    await page.waitForFunction(() => document.getElementById('approvalStatus').dataset.busy === 'true');
    assert.equal(reqs.length, 1);
    const reqA1 = reqs[0];

    await page.fill('#side', UUID_B);
    await page.waitForTimeout(300);
    assert.equal(reqs.length, 2);
    const reqB1 = reqs[1];
    assert.equal(await page.evaluate(() => document.getElementById('approvalStatus').dataset.busy), 'true');

    // A fails while B is pending: error discarded and B stays busy
    reqA1.gate.resolve({ kind: 'err', status: 500, error: 'stale A error' });
    await page.waitForTimeout(120);
    assert.equal(await page.evaluate(() => document.getElementById('approvalStatus').dataset.busy), 'true', 'stale finally must NOT clear B busy flag');
    assert.ok(!(await page.textContent('#jointError')).includes('stale A error'), 'stale A error must NOT appear for B');

    // Resolve B as open -> applied cleanly
    reqB1.gate.resolve({ kind: 'ok', body: openBody(UUID_B) });
    await page.waitForFunction(() => document.getElementById('approvalStatus').dataset.busy === 'false');
    assert.equal(await page.textContent('#connMode'), 'Muse（承認待ち）');
    assert.equal(await page.textContent('#jointError'), '');

    // Case 1 (stale success): A2 pending -> switch to B -> B resolves open -> A2 resolves quarantined -> B stays open
    await page.fill('#side', UUID_A);
    await page.waitForTimeout(300);
    const reqA2 = reqs[2];
    await page.fill('#side', UUID_B);
    await page.waitForTimeout(300);
    const reqB2 = reqs[3];
    reqB2.gate.resolve({ kind: 'ok', body: openBody(UUID_B) });
    await page.waitForFunction(() => document.getElementById('approvalStatus').dataset.busy === 'false');
    reqA2.gate.resolve({ kind: 'ok', body: quarBody(UUID_A) });
    await page.waitForTimeout(120);
    assert.equal(await page.textContent('#connMode'), 'Muse（承認待ち）', 'stale A success must NOT overwrite B');
    assert.equal(await page.evaluate(() => document.getElementById('quarantineBox').hidden), true);

    // Case 4 (A -> B -> A): first A pending -> B -> second A pending -> first A responds quarantined -> discarded -> second A responds open
    await page.fill('#side', UUID_A);
    await page.waitForTimeout(300);
    const reqAFirst = reqs[4];
    await page.fill('#side', UUID_B);
    await page.waitForTimeout(300);
    const reqBMid = reqs[5];
    await page.fill('#side', UUID_A);
    await page.waitForTimeout(300);
    const reqASecond = reqs[6];

    // Resolve stale first A as quarantined and mid B as error
    reqAFirst.gate.resolve({ kind: 'ok', body: quarBody(UUID_A) });
    reqBMid.gate.resolve({ kind: 'err', status: 500, error: 'mid B error' });
    await page.waitForTimeout(120);
    assert.equal(await page.evaluate(() => document.getElementById('approvalStatus').dataset.busy), 'true', 'old A and B must NOT clear current A busy flag');
    assert.equal(await page.evaluate(() => document.getElementById('quarantineBox').hidden), true, 'old A quarantined response must be discarded on A->B->A');
    assert.equal(await page.textContent('#jointError'), '');

    // Case 5 (normal current UUID): resolve second A as open -> applied cleanly
    reqASecond.gate.resolve({ kind: 'ok', body: openBody(UUID_A) });
    await page.waitForFunction(() => document.getElementById('approvalStatus').dataset.busy === 'false');
    assert.equal(await page.textContent('#connMode'), 'Muse（承認待ち）');
    assert.equal(await page.textContent('#jointError'), '');

    console.log('PASS R7B-08: Stale UUID target status success/error/finally and A->B->A guards');
  });
}

async function scenarioR7B09(browser) {
  await withPage(browser, { width: 1280, height: 800 }, async page => {
    await page.goto(baseUrl);
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
    await openVideo(page);
    await page.waitForFunction(() => !document.getElementById('begin').disabled);
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中');

    const pushBatch = async (startId, count) => {
      await page.evaluate(({ startId, count }) =>
        fetch('/__scenario/push_comments', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ start_id: startId, count, multiline: true }),
        }), { startId, count });
      await page.evaluate(() => window.pollJointNow());
    };

    // 1. < 500 comments: auto-follow bottom
    await pushBatch(1, 100);
    await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card').length === 100);
    const atBottom100 = await page.evaluate(() => {
      const el = document.getElementById('comments');
      return el.scrollHeight - el.scrollTop - el.clientHeight <= 24;
    });
    assert.equal(atBottom100, true, '< 500 should follow bottom');

    // 2. Reach 500 and exceed 500 while at tail -> stays at tail, DOM capped at 500
    await pushBatch(101, 400);
    await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card').length === 500);
    await pushBatch(501, 20);
    await page.waitForFunction(() => document.querySelector('#comments .comment-card:last-child')?.dataset.commentId === '520');
    assert.equal(await page.locator('#comments .comment-card').count(), 500);
    const atBottom520 = await page.evaluate(() => {
      const el = document.getElementById('comments');
      return el.scrollHeight - el.scrollTop - el.clientHeight <= 24;
    });
    assert.equal(atBottom520, true, 'tail view must keep following after 500 eviction');

    // 3. Scroll up to middle multi-line card #260, then evict 30 older variable-height cards
    const beforeAnchor = await page.evaluate(() => {
      const el = document.getElementById('comments');
      const target = el.querySelector('[data-comment-id="260"]');
      target.scrollIntoView({ block: 'start' });
      el.dispatchEvent(new Event('scroll'));
      return {
        top: target.getBoundingClientRect().top - el.getBoundingClientRect().top,
        scrollTop: el.scrollTop,
      };
    });
    assert.ok(beforeAnchor.scrollTop > 100);

    await pushBatch(521, 30);
    await page.waitForFunction(() => document.querySelector('#comments .comment-card:last-child')?.dataset.commentId === '550');
    assert.equal(await page.locator('#comments .comment-card').count(), 500);
    assert.equal(await page.isVisible('#jumpLatest'), true);
    const afterAnchor = await page.evaluate(() => {
      const el = document.getElementById('comments');
      const target = el.querySelector('[data-comment-id="260"]');
      return target.getBoundingClientRect().top - el.getBoundingClientRect().top;
    });
    assert.ok(Math.abs(afterAnchor - beforeAnchor.top) <= 2,
      `anchor #260 drifted: before=${beforeAnchor.top} after=${afterAnchor}`);

    // 4. Resize comment pane width via splitter (re-wrap multi-line cards) and evict again
    const box = await page.locator('#splitter').boundingBox();
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down();
    await page.mouse.move(box.x - 140, box.y + box.height / 2);
    await page.mouse.up();

    const beforeResizeEvict = await page.evaluate(() => {
      const el = document.getElementById('comments');
      const target = el.querySelector('[data-comment-id="300"]');
      target.scrollIntoView({ block: 'start' });
      el.dispatchEvent(new Event('scroll'));
      return target.getBoundingClientRect().top - el.getBoundingClientRect().top;
    });
    await pushBatch(551, 25);
    await page.waitForFunction(() => document.querySelector('#comments .comment-card:last-child')?.dataset.commentId === '575');
    const afterResizeEvict = await page.evaluate(() => {
      const el = document.getElementById('comments');
      const target = el.querySelector('[data-comment-id="300"]');
      return target.getBoundingClientRect().top - el.getBoundingClientRect().top;
    });
    assert.ok(Math.abs(afterResizeEvict - beforeResizeEvict) <= 2,
      `anchor #300 drifted after resize: before=${beforeResizeEvict} after=${afterResizeEvict}`);

    // 5. Viewed card itself is evicted (currently oldest is #76; scroll to top #76 and evict 25)
    await page.evaluate(() => {
      const el = document.getElementById('comments');
      el.scrollTop = 0;
      el.dispatchEvent(new Event('scroll'));
    });
    await pushBatch(576, 25);
    await page.waitForFunction(() => document.querySelector('#comments .comment-card:first-child')?.dataset.commentId === '101');
    const afterEvictedSelf = await page.evaluate(() => {
      const el = document.getElementById('comments');
      return {
        scrollTop: el.scrollTop,
        firstId: el.querySelector('.comment-card')?.dataset.commentId,
        jumpVisible: !document.getElementById('jumpLatest').hidden,
      };
    });
    assert.ok(afterEvictedSelf.scrollTop <= 2, `evicted anchor should land cleanly at top, got ${afterEvictedSelf.scrollTop}`);
    assert.equal(afterEvictedSelf.firstId, '101');
    assert.equal(afterEvictedSelf.jumpVisible, true);
    console.log('PASS R7B-09: Real Chromium 500-cap variable-height & resize anchor scroll compensation');
  });
}

async function scenarioR7C02(browser) {
  await withPage(browser, { width: 1280, height: 800 }, async page => {
    const previewReqs = [];
    const contentReqs = [];
    await page.route('**/api/joint/preview', async route => {
      const body = JSON.parse(route.request().postData() || '{}');
      const gate = deferred();
      previewReqs.push({ body, gate, route });
      const action = await gate.promise;
      if (action.kind === 'ok') {
        await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ header: action.header }) });
      } else {
        await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: action.error }) });
      }
    });
    await page.route('**/api/joint/content', async route => {
      const body = JSON.parse(route.request().postData() || '{}');
      const gate = deferred();
      contentReqs.push({ body, gate, route });
      const action = await gate.promise;
      await route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify(action.state) });
    });

    await page.goto(baseUrl);
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');

    // Session 1: start delayed preview S1P1, then switch to Session 2
    await openVideo(page);
    const sid1 = await page.evaluate(() => s.session_id);
    await page.click('#workInfoBtn');
    await page.fill('#workTitle', '旧セッション作品');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    assert.equal(previewReqs.length, 1);
    const s1p1 = previewReqs[0];

    // Switch to Session 2 via modal
    await page.click('#workInfoDoneBtn');
    await openVideo(page);
    const sid2 = await page.evaluate(() => s.session_id);
    assert.notEqual(sid2, sid1);
    await page.click('#workInfoBtn');
    await page.fill('#workTitle', '新セッション作品');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    assert.equal(previewReqs.length, 2);
    const s2p1 = previewReqs[1];
    s2p1.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: '新セッション作品' } } });
    await page.waitForFunction(() => document.getElementById('headerPreview').textContent.includes('新セッション作品'));

    // Resolve delayed S1P1 (success) -> must NOT overwrite Session 2
    s1p1.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: '旧セッション作品' } } });
    await page.waitForTimeout(120);
    assert.ok((await page.textContent('#headerPreview')).includes('新セッション作品'));
    assert.ok(!(await page.textContent('#headerPreview')).includes('旧セッション作品'));

    // Delayed error from old session -> must NOT overwrite Session 2
    await page.click('#workInfoDoneBtn');
    await openVideo(page);
    await page.click('#workInfoBtn');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const s3p1 = previewReqs[2];
    await page.click('#workInfoDoneBtn');
    await openVideo(page);
    await page.click('#workInfoBtn');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const s4p1 = previewReqs[3];
    s4p1.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: 'セッション4' } } });
    await page.waitForFunction(() => document.getElementById('headerPreview').textContent.includes('セッション4'));
    s3p1.gate.resolve({ kind: 'err', error: '旧セッション失敗' });
    await page.waitForTimeout(120);
    assert.equal(await page.textContent('#workInfoError'), '');
    assert.ok((await page.textContent('#headerPreview')).includes('セッション4'));

    // Same-session reversed order: req1 pending -> edit title -> req2 resolves -> req1 resolves (success)
    await page.fill('#workTitle', '古いタイトル');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const rev1 = previewReqs[4];
    await page.fill('#workTitle', '最新タイトル');
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const rev2 = previewReqs[5];
    rev2.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: '最新タイトル' } } });
    await page.waitForFunction(() => document.getElementById('headerPreview').textContent.includes('最新タイトル'));
    rev1.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: '古いタイトル' } } });
    await page.waitForTimeout(120);
    assert.ok((await page.textContent('#headerPreview')).includes('最新タイトル'));

    // Same-session reversed order error -> ignored
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const revErr1 = previewReqs[6];
    await page.click('#previewHeaderBtn');
    await page.waitForTimeout(100);
    const revOk2 = previewReqs[7];
    revOk2.gate.resolve({ kind: 'ok', header: { protocol: 'agenttheater/1', work: { title: '最新エラー耐性' } } });
    await page.waitForFunction(() => document.getElementById('headerPreview').textContent.includes('最新エラー耐性'));
    revErr1.gate.resolve({ kind: 'err', error: '遅延エラー' });
    await page.waitForTimeout(120);
    assert.equal(await page.textContent('#workInfoError'), '');
    assert.ok((await page.textContent('#headerPreview')).includes('最新エラー耐性'));

    // Stale notifyContentChange across session switch must not overwrite new session
    await page.click('#workInfoDoneBtn');
    await page.waitForFunction(() => !document.getElementById('begin').disabled);
    await page.click('#begin');
    await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中');
    await page.click('#workInfoBtn');
    await page.waitForSelector('#notifyContentChangeBtn:not([hidden])');
    await page.fill('#workTitle', '旧番組通知');
    await page.click('#notifyContentChangeBtn');
    await page.waitForTimeout(100);
    assert.equal(contentReqs.length, 1);
    const oldContent = contentReqs[0];
    await page.click('#workInfoDoneBtn');
    const oldSid = await page.evaluate(() => s.session_id);
    await page.evaluate(() => window.loadMediaSession(s.media_id, s.meta));
    await page.waitForFunction(prev => s && s.session_id !== prev && document.getElementById('phase').textContent === '未開始', oldSid);
    oldContent.gate.resolve({ state: { session_id: oldSid, state: 'active', work: { title: '旧番組通知' } } });
    await page.waitForTimeout(120);
    assert.equal(await page.textContent('#phase'), '未開始', 'stale content change must not reactivate new session');

    console.log('PASS R7C-02: Delayed preview & content-change responses discarded across sessions and reversals');
  });
}

async function scenarioP12E01(browser) {
  await withPage(browser, { width: 1280, height: 800 }, async page => {
    const diagReqs = [];
    const jointGetsBySid = new Map();
    page.on('request', req => {
      if (req.method() !== 'GET') return;
      const m = req.url().match(/\/api\/joint\/([0-9a-f]{32})$/);
      if (m) jointGetsBySid.set(m[1], (jointGetsBySid.get(m[1]) || 0) + 1);
    });
    await page.route('**/api/joint/*/diagnostics', async route => {
      const m = route.request().url().match(/\/api\/joint\/([0-9a-f]{32})\/diagnostics$/);
      const sid = m ? m[1] : '';
      const gate = deferred();
      diagReqs.push({ sid, gate, route });
      const action = await gate.promise;
      if (action.kind === 'ok') {
        await route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ session_id: sid, entries: action.entries }),
        });
      } else {
        await route.fulfill({
          status: action.status || 500,
          contentType: 'application/json',
          body: JSON.stringify({ error: action.error || 'diag failed' }),
        });
      }
    });

    await page.goto(baseUrl);
    await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');

    // 1. Open Session 1 and open debug panel -> hold d1 pending
    await openVideo(page);
    const sid1 = await page.evaluate(() => s.session_id);
    await page.click('#debugPanel > summary');
    await page.waitForFunction(() => document.getElementById('debugPanel').open);
    const start1 = Date.now();
    while (!diagReqs.some(r => r.sid === sid1) && Date.now() - start1 < 5000) {
      await page.waitForTimeout(50);
    }
    const d1 = diagReqs.find(r => r.sid === sid1);
    assert.ok(d1, 'expected initial diagnostics request d1 for session 1');

    // 2. While d1 is pending, switch to Session 2
    await openVideo(page);
    const sid2 = await page.evaluate(() => s.session_id);
    assert.notEqual(sid2, sid1);

    // 3. Session 2 diagnostics polling must start immediately despite pending d1
    const start2 = Date.now();
    while (!diagReqs.some(r => r.sid === sid2) && Date.now() - start2 < 5000) {
      await page.waitForTimeout(50);
    }
    const d2 = diagReqs.find(r => r.sid === sid2);
    assert.ok(d2, 'P12E-01: session 2 diagnostics polling must start while session 1 request is pending');
    d2.gate.resolve({ kind: 'ok', entries: [{ at_ms: 200, kind: 'backend', detail: 'vaapi' }] });
    await page.waitForFunction(() => document.getElementById('diagLog').textContent.includes('vaapi'));

    // 4. Stale d1 success (+ finally) must NOT overwrite session 2 diagnostics
    d1.gate.resolve({ kind: 'ok', entries: [{ at_ms: 999, kind: 'backend', detail: 'stale_old_backend' }] });
    await page.waitForTimeout(150);
    const logAfterD1 = await page.textContent('#diagLog');
    assert.ok(logAfterD1.includes('vaapi'), 'session 2 diag must remain vaapi');
    assert.ok(!logAfterD1.includes('stale_old_backend'), 'stale d1 success must be discarded');

    // 5. Wait for next diagnostics poll d3 on session 2 (past 1800ms throttle), hold pending, switch to Session 3
    const start3 = Date.now();
    while (diagReqs.filter(r => r.sid === sid2).length < 2 && Date.now() - start3 < 6000) {
      await page.waitForTimeout(50);
    }
    const sid2Reqs = diagReqs.filter(r => r.sid === sid2);
    assert.ok(sid2Reqs.length >= 2, 'session 2 diagnostics polling must continue');
    const d3 = sid2Reqs[1];

    await openVideo(page);
    const sid3 = await page.evaluate(() => s.session_id);
    assert.notEqual(sid3, sid2);

    // 6. Session 3 diagnostics polling starts (d4); stale d3 fails (500 + finally) while d4 is pending
    const start4 = Date.now();
    while (!diagReqs.some(r => r.sid === sid3) && Date.now() - start4 < 5000) {
      await page.waitForTimeout(50);
    }
    const d4 = diagReqs.find(r => r.sid === sid3);
    assert.ok(d4, 'P12E-01: session 3 diagnostics polling must start while session 2 request is pending');
    d3.gate.resolve({ kind: 'err', status: 500, error: 'stale diag failure' });
    await page.waitForTimeout(120);
    assert.equal(await page.textContent('#jointError'), '', 'stale d3 error must not leak to session 3');

    // Resolve d4, then wait for follow-up poll d5 on session 3 (proving stale d3 finally did not corrupt busy flag)
    d4.gate.resolve({ kind: 'ok', entries: [{ at_ms: 300, kind: 'backend', detail: 's3_first' }] });
    await page.waitForFunction(() => document.getElementById('diagLog').textContent.includes('s3_first'));

    const start5 = Date.now();
    while (diagReqs.filter(r => r.sid === sid3).length < 2 && Date.now() - start5 < 6000) {
      await page.waitForTimeout(50);
    }
    const sid3Reqs = diagReqs.filter(r => r.sid === sid3);
    assert.ok(sid3Reqs.length >= 2, 'session 3 follow-up diagnostics poll must fire');
    sid3Reqs[1].gate.resolve({ kind: 'ok', entries: [{ at_ms: 400, kind: 'backend', detail: 's3_second' }] });
    await page.waitForFunction(() => document.getElementById('diagLog').textContent.includes('s3_second'));
    assert.ok((jointGetsBySid.get(sid3) || 0) >= 2, 'regular joint state polling must continue on session 3');

    console.log('PASS P12E-01: Diagnostics polling resumes and continues after session switch during pending request');
  });
}

(async () => {
  const only = process.argv[3] || '';
  const browser = await chromium.launch({
    headless: true,
    args: ['--autoplay-policy=no-user-gesture-required'],
  });
  try {
    if (!only || only === 'r7a02') await scenarioR7A02(browser);
    if (!only || only === 'r7b08') await scenarioR7B08(browser);
    if (!only || only === 'r7b09') await scenarioR7B09(browser);
    if (!only || only === 'r7c02') await scenarioR7C02(browser);
    if (!only || only === 'p12e01') await scenarioP12E01(browser);
    console.log(only ? `PASS ${only}` : 'ALL PHASE 1-2D BROWSER REGRESSION SCENARIOS PASSED');
  } finally {
    await browser.close();
  }
})().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
