'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const mode = process.argv[2]; // 'rust' or 'mock'
const baseUrl = process.argv[3];
const shotDir = process.argv[4];
fs.mkdirSync(shotDir, { recursive: true });

const shot = async (page, name) => {
  await page.screenshot({ path: path.join(shotDir, name), fullPage: false });
  console.log('SHOT', name);
};

async function runRustSuite(page) {
  const errors = [];
  page.on('pageerror', e => errors.push('pageerror: ' + e.message));
  const jointPosts = [];
  page.on('request', req => {
    if (req.url().endsWith('/api/joint') && req.method() === 'POST') {
      jointPosts.push(JSON.parse(req.postData() || '{}'));
    }
  });

  await page.goto(baseUrl);
  await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  await page.waitForFunction(() => !document.getElementById('workInfoBtn').hidden);

  // 1. Initial empty state (no legacy PHASE 0-G-1 label, Museの発話モード visible)
  const htmlText = await page.textContent('body');
  assert.ok(!htmlText.includes('PHASE 0-G-1'), 'legacy PHASE 0-G-1 must be removed');
  assert.ok(htmlText.includes('Museの発話モード'), 'label Museの発話モード must be present');
  assert.equal(await page.textContent('#connMode'), 'Mock モード');
  assert.equal(await page.isDisabled('#begin'), true);
  await shot(page, '01-initial.png');

  // 2. Select video A via file selector modal
  await page.click('#fileTrigger');
  await page.waitForSelector('.folder-btn');
  await page.click('.folder-btn');
  await page.waitForSelector('.file-row');
  await page.dblclick('.file-row:has-text("テスト作品A.mp4")');
  await page.waitForFunction(() => v.readyState >= 2 && document.getElementById('videoPane').dataset.videoState === 'ready');

  // 3. Open Work Info modal -> verify default viewing_id & empty fields
  await page.click('#workInfoBtn');
  await page.waitForSelector('#workInfoModal:not([hidden])');
  assert.equal(await page.inputValue('#workViewingId'), 'テスト作品A');
  assert.equal(await page.inputValue('#workTitle'), '');
  assert.equal(await page.inputValue('#workGenre'), '');
  assert.equal(await page.inputValue('#traitPip'), '');
  assert.equal(await page.inputValue('#traitCaptions'), '');
  assert.equal(await page.inputValue('#traitAudioDesc'), '');
  const autoText = await page.textContent('#autoMetaGrid');
  assert.ok(autoText.includes('320×180') || autoText.includes('320x180'), 'resolution shown: ' + autoText);
  await page.click('#workInfoDoneBtn');
  await page.waitForFunction(() => document.getElementById('workInfoModal').hidden);

  // 4. Play video & start joint viewing with zero metadata
  await page.evaluate(() => v.play());
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await shot(page, '02-ready-mock.png');

  await page.click('#begin');
  await page.waitForFunction(() => {
    const t = document.getElementById('phase').textContent;
    return t === '共同鑑賞準備中' || t === '共同鑑賞中' || t === '解析遅延';
  }, { timeout: 15000 });

  // Verify minimal payload (no forced metadata)
  const firstStart = jointPosts.find(p => p.action === 'start');
  assert.ok(firstStart, 'start posted');
  assert.equal(firstStart.live, false);
  assert.equal(firstStart.side, null);
  assert.equal(firstStart.context, undefined, 'default start omits context');

  // 5. Playback must stay unblocked (play/pause/rate/fullscreen API/splitter)
  const t0 = await page.evaluate(() => v.currentTime);
  await page.waitForFunction(prev => v.currentTime > prev + 0.8, t0, { timeout: 10000 });
  assert.equal(await page.evaluate(() => typeof v.requestFullscreen), 'function');
  await page.evaluate(() => { v.playbackRate = 1.5; });
  assert.equal(await page.evaluate(() => v.playbackRate), 1.5);
  await page.evaluate(() => { v.playbackRate = 1.0; });

  // Normal pause must NOT stop joint viewing
  await page.evaluate(() => v.pause());
  await page.waitForTimeout(800);
  const phaseWhilePaused = await page.textContent('#phase');
  assert.ok(!phaseWhilePaused.includes('停止'), 'pause must not stop joint viewing: ' + phaseWhilePaused);
  await page.evaluate(() => v.play());

  // Splitter drag + double-click reset
  const box = await page.locator('#splitter').boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x - 120, box.y + box.height / 2);
  await page.mouse.up();
  const movedPct = await page.evaluate(() => document.getElementById('stage').style.getPropertyValue('--left-pct'));
  assert.notEqual(movedPct, '72%');
  await page.dblclick('#splitter');
  assert.equal(await page.evaluate(() => document.getElementById('stage').style.getPropertyValue('--left-pct')), '72%');

  // Wait for MockAdapter to start delivering / ACK (allow up to 25s for batch + ASR model load)
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中', { timeout: 25000 }).catch(() => {});
  await shot(page, '03-active-mock.png');

  // 6. Seek auto-resume (no #begin re-click!)
  const startCallsBeforeSeek = jointPosts.filter(p => p.action === 'start').length;
  await page.evaluate(() => { v.currentTime = 11; });
  await page.waitForFunction(() => v.currentTime >= 11.2, { timeout: 10000 });
  await page.waitForFunction(() => {
    const t = document.getElementById('phase').textContent;
    return t === '共同鑑賞中' || t === 'シーク中' || t === '解析遅延';
  }, { timeout: 12000 });
  assert.equal(jointPosts.filter(p => p.action === 'start').length, startCallsBeforeSeek, 'no re-start required after seek');

  // 7. Explicit stop -> seek must NOT auto-restart
  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止', { timeout: 10000 });
  await page.evaluate(() => { v.currentTime = 3; });
  await page.waitForTimeout(1200);
  assert.equal(await page.textContent('#phase'), '共同鑑賞停止', 'seek after explicit stop must not auto-restart');

  // 8. Commentary mode + Work Info + Preview + Start + Content Change + Diagnostics
  await page.selectOption('#commentaryMode', 'lively');
  await page.selectOption('#commentaryStyle', 'running');
  await page.click('#workInfoBtn');
  await page.waitForSelector('#workInfoModal:not([hidden])');
  await page.fill('#workViewingId', 'カスタム視聴ID');
  await page.fill('#workTitle', '人工ドラマ');
  await page.fill('#workEpisode', '第1話');
  await page.fill('#workBroadcastDate', '2026-12-26');
  await page.selectOption('#workGenre', 'ドラマ');
  await page.selectOption('#workKind', 'recording');
  await page.selectOption('#traitCaptions', 'true');
  await page.selectOption('#traitAudioDesc', 'false');
  await page.click('#previewHeaderBtn');
  await page.waitForFunction(() => !document.getElementById('headerPreview').hidden);
  const preview = JSON.parse(await page.textContent('#headerPreview'));
  assert.equal(preview.protocol, 'agenttheater/1');
  assert.equal(preview.work.viewing_id, 'カスタム視聴ID');
  assert.equal(preview.traits.picture_in_picture, null);
  assert.equal(preview.traits.captions, true);
  assert.equal(preview.traits.audio_description, false);
  assert.equal(preview.commentary.mode, 'lively');
  assert.equal(preview.commentary.style, 'running');
  await page.locator('#headerPreview').scrollIntoViewIfNeeded();
  await shot(page, '04-work-info-preview.png');
  await page.click('#workInfoDoneBtn');

  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled, { timeout: 10000 });
  const customStart = jointPosts.filter(p => p.action === 'start').at(-1);
  assert.equal(customStart.context.work.viewing_id, 'カスタム視聴ID');
  assert.equal(customStart.context.commentary.mode, 'lively');

  // Notify content change during active viewing
  await page.click('#workInfoBtn');
  await page.waitForSelector('#notifyContentChangeBtn:not([hidden])');
  await page.fill('#workTitle', '人工ドラマ後半');
  await page.click('#notifyContentChangeBtn');
  await page.waitForFunction(() => document.getElementById('workInfoStatus').textContent.includes('番組変更を通知しました'));
  await page.click('#workInfoDoneBtn');

  // Open diagnostics panel
  await page.click('#debugPanel > summary');
  await page.waitForFunction(() => document.getElementById('positions').children.length >= 10);
  await page.waitForFunction(() => document.getElementById('diagLog').textContent.includes('started'), { timeout: 10000 });
  await page.screenshot({ path: path.join(shotDir, '05-diagnostics.png'), fullPage: true });
  console.log('SHOT', '05-diagnostics.png');

  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止', { timeout: 10000 });

  // 9. Switch to video B -> verify work-specific metadata reset
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row:has-text("テスト作品B.mp4")');
  await page.dblclick('.file-row:has-text("テスト作品B.mp4")');
  await page.waitForFunction(() => document.getElementById('selectedFileName').textContent === 'テスト作品B.mp4' && v.readyState >= 2);
  await page.click('#workInfoBtn');
  assert.equal(await page.inputValue('#workViewingId'), 'テスト作品B');
  assert.equal(await page.inputValue('#workTitle'), '');
  assert.equal(await page.inputValue('#workGenre'), '');
  assert.equal(await page.inputValue('#traitCaptions'), '');
  await page.click('#workInfoDoneBtn');

  // 10. Invalid UUID and Muse-disabled server check
  await page.fill('#side', 'not-a-uuid');
  await page.waitForFunction(() => document.getElementById('connMode').textContent === 'UUID 形式エラー');
  assert.equal(await page.isDisabled('#begin'), true);

  await page.fill('#side', '00000000-0000-4000-8000-000000000001');
  await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 無効（Mockのみ）');
  assert.equal(await page.isDisabled('#begin'), true);
  assert.equal(await page.isVisible('#approveTargetBtn'), false);

  assert.deepEqual(errors, [], 'unexpected pageerrors: ' + errors.join('\n'));
  console.log('PASS R6B Suite A (Real Rust Core + MockAdapter + Chromium)');
}

async function runMockContractSuite(page) {
  const errors = [];
  page.on('pageerror', e => errors.push('pageerror: ' + e.message));
  await page.addInitScript(() => { window.__xss = 0; });

  await page.goto(baseUrl);
  await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');

  // Select video
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row');
  await page.dblclick('.file-row');
  await page.waitForFunction(() => v.readyState >= 2);
  await page.evaluate(() => v.play());
  await page.waitForFunction(() => !document.getElementById('begin').disabled);

  // 1. Mock comments: 510 comments, ACK-only skipped, XSS non-exec, missed > 0, scroll lock, dedup
  await page.click('#begin');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card').length === 500, { timeout: 10000 });
  assert.equal(await page.evaluate(() => window.__xss), 0, 'XSS must NOT execute');
  const firstBatchText = await page.textContent('#comments');
  assert.ok(!firstBatchText.includes('ACK sess-b11 11'), 'ACK-only reply must not render');
  assert.ok(firstBatchText.includes('<img src=x onerror='), 'unsafe HTML rendered as text');

  // Trigger missed > 0 while user scrolled to top
  await page.evaluate(() => {
    const el = document.getElementById('comments');
    el.scrollTop = 0;
    el.dispatchEvent(new Event('scroll'));
  });
  await page.evaluate(() => fetch('/__scenario/missed_batch', { method: 'POST' }));
  await page.waitForFunction(() => !document.getElementById('commentMissedNotice').hidden, { timeout: 10000 });
  const scrollTopAfter = await page.evaluate(() => document.getElementById('comments').scrollTop);
  assert.equal(scrollTopAfter, 0, 'must NOT force scroll to bottom while reading history');
  assert.equal(await page.isVisible('#jumpLatest'), true);
  assert.equal(await page.locator('#comments .comment-card').count(), 500, 'DOM capped at 500');
  await shot(page, '06-comments-scroll-missed.png');

  await page.click('#jumpLatest');
  await page.waitForFunction(() => document.getElementById('jumpLatest').hidden);

  // 2. Governor degraded -> human-friendly label + debug details
  await page.evaluate(() => fetch('/__scenario/degraded', { method: 'POST' }));
  await page.waitForFunction(() => document.getElementById('phase').textContent === '解析遅延', { timeout: 10000 });
  await page.click('#debugPanel > summary');
  await page.waitForFunction(() => document.getElementById('positions').textContent.includes('縮退中'));
  await page.click('#debugPanel > summary');

  // 3. Network disconnect clears last healthy state
  await page.route('**/api/joint/*', route => {
    if (route.request().url().endsWith('/comments') || route.request().url().includes('/comments?')) return route.continue();
    if (route.request().url().includes('/targets/')) return route.continue();
    if (route.request().url().includes('/capabilities')) return route.continue();
    return route.abort();
  });
  await page.waitForFunction(() => document.getElementById('phase').textContent === '状態不明（通信断）', { timeout: 10000 });
  await page.unroute('**/api/joint/*');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '解析遅延', { timeout: 10000 });

  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止', { timeout: 10000 });

  // 4. Switch session -> comments isolated & cursor reset
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row');
  await page.dblclick('.file-row');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card').length === 0, { timeout: 10000 });
  assert.equal(await page.textContent('#commentCount'), '0件');
  assert.equal(await page.evaluate(() => document.getElementById('commentMissedNotice').hidden), true);

  // 5. Muse Approval Modal + Delivery Unknown + Quarantine Release + Retired Session Guard
  const fakeUuid = '00000000-0000-4000-8000-000000000002';
  await page.evaluate(() => fetch('/__scenario/reset_target', { method: 'POST' }));
  await page.fill('#side', fakeUuid);
  await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）');
  assert.equal(await page.isDisabled('#begin'), true, 'cannot start Muse before explicit approval');
  await page.click('#approveTargetBtn');
  await page.waitForSelector('#approvalModal:not([hidden])');
  assert.equal(await page.isDisabled('#confirmApproveBtn'), true);
  await shot(page, '07-muse-approval.png');
  await page.check('#approvalConfirmCheck');
  assert.equal(await page.isDisabled('#confirmApproveBtn'), false);
  await page.click('#confirmApproveBtn');
  await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse 承認済み（未開始）');
  await page.waitForFunction(() => !document.getElementById('begin').disabled);

  await page.evaluate(() => v.play());
  await page.click('#begin');
  await page.waitForFunction(() => document.getElementById('phase').textContent === 'Museの応答待ち' || document.getElementById('phase').textContent === '共同鑑賞中');

  // Trigger delivery unknown + quarantine
  await page.evaluate(() => fetch('/__scenario/delivery_unknown', { method: 'POST' }));
  await page.waitForFunction(() => document.getElementById('phase').textContent === '配送不明', { timeout: 10000 });
  await page.waitForSelector('#quarantineBox:not([hidden])');
  assert.ok((await page.textContent('#quarantineMeta')).includes('fake-b4'));
  assert.equal(await page.isDisabled('#releaseQuarantineBtn'), true);
  assert.equal(await page.isDisabled('#begin'), true);
  await page.locator('#quarantineBox').scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(shotDir, '08-quarantine-release.png'), fullPage: true });
  console.log('SHOT', '08-quarantine-release.png');

  // Explicit release
  await page.check('#releaseAckCheck');
  assert.equal(await page.isDisabled('#releaseQuarantineBtn'), false);
  await page.click('#releaseQuarantineBtn');
  await page.waitForFunction(() => document.getElementById('jointError').textContent.includes('隔離を解除しました'));
  await page.locator('#quarantineBox').scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(shotDir, '09-after-release.png'), fullPage: true });
  console.log('SHOT', '09-after-release.png');
  // Must NOT auto-restart and old session stays retired!
  assert.equal(await page.isDisabled('#begin'), true, 'retired session must stay non-startable after release');
  assert.equal(await page.isVisible('#newSessionBtn'), true);

  // Create new session -> requires re-approval
  await page.click('#newSessionBtn');
  await page.waitForFunction(() => document.getElementById('connMode').textContent === 'Muse（承認待ち）', { timeout: 10000 });
  assert.equal(await page.isDisabled('#begin'), true, 'new session requires re-approval');

  assert.deepEqual(errors, [], 'unexpected pageerrors: ' + errors.join('\n'));
  console.log('PASS R6B Suite B (R6A Contract Mock + Muse Approval + Quarantine + 500 Comments + Chromium)');
}

(async () => {
  const browser = await chromium.launch({
    headless: true,
    args: ['--autoplay-policy=no-user-gesture-required'],
  });
  try {
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();
    page.setDefaultTimeout(12000);
    if (mode === 'rust') await runRustSuite(page);
    else await runMockContractSuite(page);
  } finally {
    await browser.close();
  }
})().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
