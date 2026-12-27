'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const mode = process.argv[2]; // 'contract' | 'player-only' | 'mock' | 'fake-sdk'
const baseUrl = process.argv[3];
const shotDir = process.argv[4];
const sdkDir = process.argv[5] || '';
fs.mkdirSync(shotDir, { recursive: true });

async function shot(page, name, fullPage = false) {
  await page.screenshot({ path: path.join(shotDir, name), fullPage });
  console.log('SHOT', name);
}

async function waitReadyVideo(page, nameSubstr) {
  const prevSid = await page.evaluate(() => (typeof s !== 'undefined' && s ? s.session_id : null));
  await page.click('#fileTrigger');
  await page.waitForSelector('.file-row');
  if (nameSubstr) {
    await page.dblclick(`.file-row:has-text("${nameSubstr}")`);
  } else {
    await page.dblclick('.file-row');
  }
  await page.waitForFunction(
    prev => typeof s !== 'undefined' && s && s.session_id !== prev && v.readyState >= 2 &&
      document.getElementById('videoPane').dataset.videoState === 'ready',
    prevSid,
    { timeout: 15000 }
  );
  await page.evaluate(() => v.play());
  await page.waitForFunction(() => !v.paused && s && ['playing', 'pause'].includes(s.view.state));
}

async function approveTarget(page, uuid) {
  await page.fill('#side', uuid);
  await page.waitForFunction(() => !document.getElementById('approveTargetBtn').hidden && !document.getElementById('approveTargetBtn').disabled);
  await page.click('#approveTargetBtn');
  await page.waitForSelector('#approvalModal:not([hidden])');
  assert.equal((await page.textContent('#approvalTargetUuid')).trim(), uuid);
  await page.check('#approvalConfirmCheck');
  await page.click('#confirmApproveBtn');
  await page.waitForFunction(() => document.getElementById('approvalModal').hidden);
}

async function setSdkMode(file, value) {
  const tmp = path.join(sdkDir, 'next.tmp');
  fs.writeFileSync(tmp, value, 'utf8');
  fs.renameSync(tmp, path.join(sdkDir, file));
}

async function runContractSuite(browser) {
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await ctx.newPage();
  page.setDefaultTimeout(12000);
  const errors = [];
  page.on('pageerror', e => errors.push('pageerror: ' + e.message));
  await page.addInitScript(() => { window.__xss = 0; });

  await page.goto(baseUrl);
  await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  await page.waitForFunction(() => !document.getElementById('commentComposer').hidden);
  assert.equal((await page.textContent('#commentPane h2')).trim(), 'コメント');

  // W12: Before session / before start -> disabled with reason, draft preserved
  await page.fill('#commentInput', '開始前の下書き');
  assert.equal(await page.isDisabled('#commentSend'), true);
  assert.match(await page.textContent('#commentStatusNote'), /共同鑑賞を開始/);

  // Open video & keep draft
  await waitReadyVideo(page);
  assert.equal(await page.inputValue('#commentInput'), '開始前の下書き');
  assert.equal(await page.isDisabled('#commentSend'), true);

  // Start Mock joint viewing
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled);
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中');
  assert.equal(await page.isDisabled('#commentSend'), false);

  // Track comment POST requests
  const commentPosts = [];
  page.on('request', req => {
    if (req.url().endsWith('/api/joint/comment') && req.method() === 'POST') {
      commentPosts.push(JSON.parse(req.postData() || '{}'));
    }
  });

  // W01: Keyboard events, IME, repeat, propagation, Enter newline, Ctrl+Enter send, emoji count, lone surrogate
  await page.evaluate(() => {
    window.__leakedKeys = [];
    window.addEventListener('keydown', e => { window.__leakedKeys.push(e.key); });
  });
  await page.fill('#commentInput', '1行目');
  await page.focus('#commentInput');
  await page.keyboard.press('Enter');
  await page.keyboard.type('2行目');
  assert.equal(await page.inputValue('#commentInput'), '1行目\n2行目');
  assert.equal(commentPosts.length, 0);

  // Synthetic IME composition events: must NOT send
  await page.evaluate(() => {
    const el = document.getElementById('commentInput');
    el.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true, data: 'へんかん' }));
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, isComposing: true, bubbles: true, cancelable: true }));
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, keyCode: 229, bubbles: true, cancelable: true }));
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, bubbles: true, cancelable: true }));
    el.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, data: '変換' }));
    // Repeat keydown: must NOT send
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', ctrlKey: true, repeat: true, bubbles: true, cancelable: true }));
    // Player-like shortcut keys must not leak to window
    el.dispatchEvent(new KeyboardEvent('keydown', { key: ' ', bubbles: true }));
    el.dispatchEvent(new KeyboardEvent('keydown', { key: 'k', bubbles: true }));
  });
  await page.waitForTimeout(150);
  assert.equal(commentPosts.length, 0, 'IME / repeat must never POST');
  const leaked = await page.evaluate(() => window.__leakedKeys);
  assert.deepEqual(leaked, [], 'non-Escape keys must not leak from commentInput');

  // Unicode scalar count (emoji = 1 each) & over-limit guard
  await page.fill('#commentInput', '😀'.repeat(500));
  assert.equal(await page.textContent('#commentCharCount'), '500 / 500');
  assert.equal(await page.isDisabled('#commentSend'), false);
  await page.fill('#commentInput', '😀'.repeat(501));
  assert.equal(await page.textContent('#commentCharCount'), '501 / 500');
  assert.equal(await page.isDisabled('#commentSend'), true);
  assert.match(await page.textContent('#commentError'), /500文字/);

  // Lone surrogate replaced with U+FFFD before sending
  await page.evaluate(() => {
    const el = document.getElementById('commentInput');
    el.value = 'あ\uD800い';
    el.dispatchEvent(new Event('input', { bubbles: true }));
  });
  await page.click('#commentSend');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card--user').length === 1);
  assert.equal(commentPosts.at(-1).text, 'あ\uFFFDい');
  assert.equal(commentPosts.at(-1).target, null, 'Mock must explicitly send target: null');
  assert.match(commentPosts.at(-1).request_id, /^[0-9a-f]{32}$/);
  assert.equal(await page.inputValue('#commentInput'), '');

  // Ctrl+Enter sends multiline comment
  await page.fill('#commentInput', 'ここ好きだな\n音楽もいい');
  await page.focus('#commentInput');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card--user').length === 2);
  assert.equal(commentPosts.at(-1).text, 'ここ好きだな\n音楽もいい');

  // Queued comment must NOT show a delivery sequence number
  const queuedMeta = await page.textContent('#comments .comment-card--user:last-child .comment-batch');
  assert.equal(queuedMeta.trim(), '');

  // W02 + W07: User ACK-like line shown; Muse ACK-only hidden; XSS escaped
  await page.fill('#commentInput', 'ACK sess-b1 9');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card--user').length === 3);
  await page.fill('#commentInput', '<img src=x onerror="window.__xss=1"> <script>window.__xss=2</script>');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card--user').length === 4);

  await page.evaluate(() => fetch('/__scenario/push_muse', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ text: 'ACK sess-b2 2' }),
  }));
  await page.evaluate(() => fetch('/__scenario/push_muse', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ text: 'いい場面ですね！ <img src=x onerror="window.__xss=3">' }),
  }));
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card--muse').length === 1);
  assert.equal(await page.evaluate(() => window.__xss), 0, 'XSS must never execute');
  const allText = await page.textContent('#comments');
  assert.ok(allText.includes('ACK sess-b1 9'), 'user ACK-like text must stay visible');
  assert.ok(!allText.includes('ACK sess-b2 2'), 'Muse ACK-only line must stay hidden');
  assert.ok(allText.includes('<img src=x onerror="window.__xss=1">'));
  assert.ok(allText.includes('あなた') && allText.includes('Muse'));
  const layoutCheck = await page.evaluate(() => {
    const u = document.querySelector('#comments .comment-card--user');
    const m = document.querySelector('#comments .comment-card--muse');
    return {
      uMargin: parseFloat(getComputedStyle(u).marginLeft),
      mMargin: parseFloat(getComputedStyle(m).marginLeft),
      uBodyChildren: u.querySelector('.comment-body').children.length,
    };
  });
  assert.ok(layoutCheck.uMargin > layoutCheck.mMargin, 'user card indented relative to Muse card');
  assert.equal(layoutCheck.uBodyChildren, 0);

  // W03: updates change state in-place without recreating DOM node
  const firstUserId = await page.evaluate(() => document.querySelector('#comments .comment-card--user').dataset.commentId);
  await page.evaluate(cid => {
    window.__firstUserCard = document.querySelector(`#comments .comment-card[data-comment-id="${cid}"]`);
  }, firstUserId);
  await page.evaluate(cid => fetch('/__scenario/update_comment', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ comment_id: Number(cid), state: 'sending', delivery: 2, batch_id: 'b-2' }),
  }), firstUserId);
  await page.waitForFunction(cid => {
    const c = document.querySelector(`#comments .comment-card[data-comment-id="${cid}"]`);
    return c?.querySelector('.comment-state')?.textContent === '送信中';
  }, firstUserId);
  assert.equal(await page.evaluate(() => window.__firstUserCard === document.querySelector(`#comments .comment-card[data-comment-id="${window.__firstUserCard.dataset.commentId}"]`)), true);

  await page.evaluate(cid => fetch('/__scenario/update_comment', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ comment_id: Number(cid), state: 'accepted', delivery: 2, batch_id: 'b-2' }),
  }), firstUserId);
  await page.waitForFunction(cid => {
    const c = document.querySelector(`#comments .comment-card[data-comment-id="${cid}"]`);
    return c?.querySelector('.comment-state')?.textContent === '送信済み';
  }, firstUserId);
  const stateLabel = await page.textContent(`#comments .comment-card[data-comment-id="${firstUserId}"] .comment-state`);
  assert.ok(!stateLabel.includes('既読'), 'accepted must not say 既読');
  assert.equal(await page.evaluate(cid => window.__firstUserCard === document.querySelector(`#comments .comment-card[data-comment-id="${cid}"]`), firstUserId), true);
  assert.equal(await page.textContent(`#comments .comment-card[data-comment-id="${firstUserId}"] .comment-batch`), '#2');

  await shot(page, '01-mixed-comments.png');

  // W08 + W09: Focus, value, selection preserved across polls; video playback unaffected
  const tBefore = await page.evaluate(() => v.currentTime);
  await page.fill('#commentInput', 'ポーリング中の入力テスト');
  await page.focus('#commentInput');
  await page.evaluate(() => {
    const el = document.getElementById('commentInput');
    el.setSelectionRange(3, 8);
  });
  await page.waitForTimeout(1600);
  const preserved = await page.evaluate(() => {
    const el = document.getElementById('commentInput');
    return {
      active: document.activeElement === el,
      value: el.value,
      start: el.selectionStart,
      end: el.selectionEnd,
      paused: v.paused,
      time: v.currentTime,
    };
  });
  assert.equal(preserved.active, true);
  assert.equal(preserved.value, 'ポーリング中の入力テスト');
  assert.equal(preserved.start, 3);
  assert.equal(preserved.end, 8);
  assert.equal(preserved.paused, false);
  assert.ok(preserved.time > tBefore + 0.5, 'video must continue playing');
  await page.fill('#commentInput', '');

  // W04: Race between POST and Muse comment (no missing or duplicate)
  await page.evaluate(() => fetch('/__scenario/race_next_comment', { method: 'POST' }));
  await page.fill('#commentInput', '競合テスト発言');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('割り込みMuse感想') &&
    document.getElementById('comments').textContent.includes('競合テスト発言'));
  const raceCounts = await page.evaluate(() => {
    const bodies = [...document.querySelectorAll('#comments .comment-body')].map(e => e.textContent);
    return {
      user: bodies.filter(t => t === '競合テスト発言').length,
      muse: bodies.filter(t => t === '割り込みMuse感想').length,
    };
  });
  assert.deepEqual(raceCounts, { user: 1, muse: 1 });

  // W05: Network abort/timeout keeps draft, no auto-retry, manual retry uses same request_id
  const postsBeforeDrop = commentPosts.length;
  await page.route('**/api/joint/comment', route => route.abort('timedout'));
  await page.fill('#commentInput', '通信断テスト');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('commentError').textContent.includes('受付を確認できません'));
  assert.equal(await page.inputValue('#commentInput'), '通信断テスト');
  const firstDropReqId = commentPosts.at(-1).request_id;
  await page.waitForTimeout(1800);
  assert.equal(commentPosts.length, postsBeforeDrop + 1, 'no auto-retry after timeout');

  // Unroute and manual retry -> SAME request_id
  await page.unroute('**/api/joint/comment');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('通信断テスト'));
  assert.equal(commentPosts.at(-1).request_id, firstDropReqId, 'manual retry must reuse request_id');
  assert.equal(await page.inputValue('#commentInput'), '');

  // If draft is edited after timeout, NEW request_id is generated
  await page.route('**/api/joint/comment', route => route.abort('timedout'));
  await page.fill('#commentInput', '編集前');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('commentError').textContent.includes('受付を確認できません'));
  const editedBeforeId = commentPosts.at(-1).request_id;
  await page.unroute('**/api/joint/comment');
  await page.fill('#commentInput', '編集後');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('編集後'));
  assert.notEqual(commentPosts.at(-1).request_id, editedBeforeId, 'edited text must use new request_id');

  // If server actually accepted before abort, GET /comments reconciles and clears draft
  await page.evaluate(() => fetch('/__scenario/accept_then_drop', { method: 'POST' }));
  await page.fill('#commentInput', 'サーバ側受理済み');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('サーバ側受理済み'));
  await page.waitForFunction(() => document.getElementById('commentInput').value === '');

  // AT-02: Unconfirmed pending request must NEVER bypass disabled conditions
  await page.route('**/api/joint/comment', route => route.abort('timedout'));
  await page.fill('#commentInput', 'AT02保留要求');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('commentError').textContent.includes('受付を確認できません'));
  const at02ReqId = commentPosts.at(-1).request_id;
  const postsBeforeAt02 = commentPosts.length;
  await page.unroute('**/api/joint/comment');

  const assertCannotSendWithPending = async (label) => {
    assert.equal(await page.isDisabled('#commentSend'), true, `AT-02 #commentSend must be disabled during ${label}`);
    assert.equal(await page.inputValue('#commentInput'), 'AT02保留要求', `AT-02 draft must stay during ${label}`);
    await page.focus('#commentInput');
    await page.keyboard.press('Control+Enter');
    await page.evaluate(() => document.getElementById('commentSend').click());
    await page.waitForTimeout(150);
    assert.equal(commentPosts.length, postsBeforeAt02, `AT-02 must NOT POST during ${label}`);
  };

  // (1) stopped
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'stopped', stopped: { code: 'requested', message: '停止しました' }, queued: 0, gov: 'normal', adapter: 'mock', target: null }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('停止中'));
  await assertCannotSendWithPending('stopped');

  // (2) safestop
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', stopped: null, queued: 0, gov: 'safestop', adapter: 'mock', target: null }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('SafeStop'));
  await assertCannotSendWithPending('safestop');

  // (3) queue full
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', queued: 10, gov: 'normal', adapter: 'mock', target: null }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('上限'));
  await assertCannotSendWithPending('queue_full');

  // (4) unapproved Muse target (adapter=muse, target=null)
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', queued: 0, gov: 'normal', adapter: 'muse', target: null }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('未承認'));
  await assertCannotSendWithPending('unapproved_muse');

  // (5) state fetch failure (jointFetchError)
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', queued: 0, gov: 'normal', adapter: 'mock', target: null }),
  }));
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);
  const at02Sid = await page.evaluate(() => s.session_id);
  await page.route(`**/api/joint/${at02Sid}`, route => route.abort('failed'));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('サーバー状態を確認できない'));
  await assertCannotSendWithPending('joint_fetch_error');
  await page.unroute(`**/api/joint/${at02Sid}`);
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);

  // (6) stopping (changing === true)
  let releaseStop;
  const stopGate = new Promise(r => { releaseStop = r; });
  await page.route('**/api/joint', async route => {
    const body = JSON.parse(route.request().postData() || '{}');
    if (body.action === 'stop') {
      await stopGate;
    }
    return route.continue();
  });
  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('切り替え中'));
  await assertCannotSendWithPending('stopping');
  releaseStop();
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');
  await assertCannotSendWithPending('after_stop');
  await page.unroute('**/api/joint');

  // (7) blocked (delivery_unknown) — and keep checking recovery on a fresh session
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'stopped', gov: 'normal', blocked: true }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('配送結果が不明'));
  await assertCannotSendWithPending('blocked');

  // Recovery on fresh session (session switch clears old pendingCommentReq)
  await waitReadyVideo(page);
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled);
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);
  // Session switch clears old pendingCommentReq so fresh session gets a clean new request_id
  assert.equal(await page.textContent('#commentSend'), '送信');

  // Verify recovery WITHOUT session switch: drop -> blocked (wait) -> back to active -> manual retry reuses request_id
  await page.route('**/api/joint/comment', route => route.abort('timedout'));
  await page.fill('#commentInput', 'AT02回復再送');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('commentError').textContent.includes('受付を確認できません'));
  const retryReqId = commentPosts.at(-1).request_id;
  const postsBeforeRecover = commentPosts.length;
  await page.unroute('**/api/joint/comment');
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', queued: 10, gov: 'normal' }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('上限'));
  assert.equal(await page.isDisabled('#commentSend'), true);
  await page.waitForTimeout(1200);
  assert.equal(commentPosts.length, postsBeforeRecover, 'no auto-retry while blocked');
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'active', queued: 0, gov: 'normal' }),
  }));
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);
  assert.equal(await page.textContent('#commentSend'), '再確認して送信');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('AT02回復再送'));
  assert.equal(commentPosts.at(-1).request_id, retryReqId, 'manual retry after recovery must reuse request_id');
  assert.equal(await page.inputValue('#commentInput'), '');

  // AT-02 also verify stopped reconciliation via GET /comments clears draft without POST
  await page.evaluate(() => fetch('/__scenario/accept_then_drop', { method: 'POST' }));
  await page.fill('#commentInput', '停止中照合テスト');
  await page.click('#commentSend');
  await page.waitForFunction(() => document.getElementById('commentError').textContent.includes('受付を確認できません'));
  const postsBeforeStopCheck = commentPosts.length;
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ state: 'stopped', stopped: { code: 'requested', message: '停止しました' } }),
  }));
  await page.waitForFunction(() => document.getElementById('commentInput').value === '');
  assert.equal(commentPosts.length, postsBeforeStopCheck, 'reconcile while stopped must use GET only');
  assert.ok((await page.textContent('#comments')).includes('停止中照合テスト'));

  // Re-open fresh active session to continue W06/W12/AT-03/W10/AT-04
  await waitReadyVideo(page);
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled);
  for (const [idx, text] of [[1, '1件目'], [2, 'ここ好きだな\n音楽もいい'], [3, '3件目']]) {
    await page.fill('#commentInput', text);
    await page.waitForFunction(() => !document.getElementById('commentSend').disabled);
    await page.click('#commentSend');
    await page.waitForFunction(n => document.querySelectorAll('#comments .comment-card--user').length === n, idx);
  }

  // W06: not_sent has restore button; unknown has NO restore/resend button
  const ids = await page.evaluate(() => [...document.querySelectorAll('#comments .comment-card--user')].map(e => Number(e.dataset.commentId)));
  const notSentId = ids[1];
  const unknownId = ids[2];
  await page.evaluate(cid => fetch('/__scenario/update_comment', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ comment_id: cid, state: 'not_sent', delivery: null, batch_id: null }),
  }), notSentId);
  await page.evaluate(cid => fetch('/__scenario/update_comment', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ comment_id: cid, state: 'unknown', delivery: 3, batch_id: 'b-3' }),
  }), unknownId);
  await page.waitForFunction(([ns, uk]) => {
    const c1 = document.querySelector(`.comment-card[data-comment-id="${ns}"]`);
    const c2 = document.querySelector(`.comment-card[data-comment-id="${uk}"]`);
    return c1?.querySelector('.comment-restore') && c2?.querySelector('.comment-state')?.textContent.includes('届いたか不明');
  }, [notSentId, unknownId]);
  assert.equal(await page.locator(`.comment-card[data-comment-id="${unknownId}"] button`).count(), 0, 'unknown must have NO button');

  // Restore button disabled while draft non-empty
  await page.fill('#commentInput', '既存の下書き');
  assert.equal(await page.isDisabled(`.comment-card[data-comment-id="${notSentId}"] .comment-restore`), true);
  await shot(page, '02-states-not-sent-unknown.png');
  await page.fill('#commentInput', '');
  assert.equal(await page.isDisabled(`.comment-card[data-comment-id="${notSentId}"] .comment-restore`), false);
  await page.click(`.comment-card[data-comment-id="${notSentId}"] .comment-restore`);
  assert.equal(await page.inputValue('#commentInput'), 'ここ好きだな\n音楽もいい');

  // W12: Pause, Seek (interrupted), Completed allow sending; Queue full, SafeStop, Stopped, Blocked disable with reason
  await page.evaluate(() => v.pause());
  assert.equal(await page.isDisabled('#commentSend'), false);
  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ state: 'interrupted' }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('シーク中'));
  assert.equal(await page.isDisabled('#commentSend'), false);

  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ state: 'completed' }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('視聴完了後'));
  assert.equal(await page.isDisabled('#commentSend'), false);
  // AT-03: stop button must stay enabled in completed state
  assert.equal(await page.isDisabled('#stop'), false, 'AT-03 #stop must be enabled in completed state');
  await page.click('#commentSend'); // queue comment while completed
  await page.waitForFunction(() => {
    const cards = [...document.querySelectorAll('#comments .comment-card--user')];
    return cards.some(c => c.textContent.includes('ここ好きだな') && c.querySelector('.comment-state')?.textContent === '送信待ち');
  });
  // Clicking stop while completed transitions queued comment to not_sent and disables composer
  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');
  await page.waitForFunction(() => {
    const cards = [...document.querySelectorAll('#comments .comment-card--user')];
    return cards.filter(c => c.querySelector('.comment-state')?.textContent === '未送信').length >= 2;
  });
  await page.fill('#commentInput', 'ここ好きだな\n音楽もいい');
  assert.equal(await page.isDisabled('#commentSend'), true);

  // Re-open fresh active session for remaining W12 checks
  await waitReadyVideo(page);
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled);
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);

  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ state: 'active', queued: 10 }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('上限'));
  assert.equal(await page.isDisabled('#commentSend'), true);

  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ state: 'active', queued: 0, gov: 'safestop' }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('SafeStop'));
  assert.equal(await page.isDisabled('#commentSend'), true);

  await page.evaluate(() => fetch('/__scenario/set_joint', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ state: 'stopped', gov: 'normal', blocked: true }),
  }));
  await page.waitForFunction(() => document.getElementById('commentStatusNote').textContent.includes('配送結果が不明'));
  assert.equal(await page.isDisabled('#commentSend'), true);
  assert.equal(await page.inputValue('#commentInput'), 'ここ好きだな\n音楽もいい');
  await shot(page, '03-disabled-reason.png');

  // Open a new session after retired delivery_unknown session; draft must remain intact
  await waitReadyVideo(page);
  assert.equal(await page.inputValue('#commentInput'), 'ここ好きだな\n音楽もいい');
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => !document.getElementById('stop').disabled);
  await page.waitForFunction(() => !document.getElementById('commentSend').disabled);

  // AT-04: Push 720+ comments (including user request_ids) and confirm all internal maps/sets stay bounded at 500
  await page.evaluate(() => fetch('/__scenario/push_bulk', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ count: 720 }),
  }));
  await page.waitForFunction(() => document.querySelectorAll('#comments .comment-card').length === 500);
  const countsAfterBulk = await page.evaluate(() => ({
    dom: document.querySelectorAll('#comments .comment-card').length,
    state: window.getCommentStateCounts(),
  }));
  assert.equal(countsAfterBulk.dom, 500);
  assert.equal(countsAfterBulk.state.items, 500);
  assert.equal(countsAfterBulk.state.ids, 500);
  assert.equal(countsAfterBulk.state.cards, 500);
  assert.ok(countsAfterBulk.state.requestIds <= 500 && countsAfterBulk.state.requestIds > 0,
    `AT-04 requestIds out of bounds: ${JSON.stringify(countsAfterBulk)}`);

  // W10: scroll anchor preserved, jump-latest does NOT overlap composer
  await page.evaluate(() => {
    const el = document.getElementById('comments');
    el.scrollTop = Math.floor(el.scrollHeight * 0.5);
    el.dispatchEvent(new Event('scroll'));
  });
  const anchorCheck = await page.evaluate(() => {
    const el = document.getElementById('comments');
    const cRect = el.getBoundingClientRect();
    const anchor = [...el.children].find(ch => ch.getBoundingClientRect().bottom > cRect.top + 1);
    return { id: anchor?.dataset.commentId, topOffset: anchor ? anchor.getBoundingClientRect().top - cRect.top : 0 };
  });
  await page.evaluate(() => fetch('/__scenario/push_bulk', {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ count: 15 }),
  }));
  await page.waitForFunction(() => !document.getElementById('jumpLatest').hidden);
  const afterAnchor = await page.evaluate(cid => {
    const el = document.getElementById('comments');
    const cRect = el.getBoundingClientRect();
    const card = el.querySelector(`.comment-card[data-comment-id="${cid}"]`);
    const jRect = document.getElementById('jumpLatest').getBoundingClientRect();
    const compRect = document.getElementById('commentComposer').getBoundingClientRect();
    return {
      count: el.querySelectorAll('.comment-card').length,
      topOffset: card ? card.getBoundingClientRect().top - cRect.top : null,
      jumpBottom: jRect.bottom,
      composerTop: compRect.top,
    };
  }, anchorCheck.id);
  assert.equal(afterAnchor.count, 500);
  assert.ok(afterAnchor.topOffset !== null && Math.abs(afterAnchor.topOffset - anchorCheck.topOffset) < 2,
    `scroll anchor shifted: before=${anchorCheck.topOffset} after=${afterAnchor.topOffset}`);
  assert.ok(afterAnchor.jumpBottom <= afterAnchor.composerTop,
    `jumpLatest overlaps composer: jumpBottom=${afterAnchor.jumpBottom} composerTop=${afterAnchor.composerTop}`);
  await shot(page, '04-500cap-jump-latest.png');
  await page.click('#jumpLatest');
  await page.waitForFunction(() => document.getElementById('jumpLatest').hidden);

  // W11: A -> B -> A stale response isolation & draft preservation
  let releaseStale;
  const staleGate = new Promise(r => { releaseStale = r; });
  let releaseStalePost;
  const stalePostGate = new Promise(r => { releaseStalePost = r; });
  let stalledGet = false;
  let stalledPost = false;
  const sidA = await page.evaluate(() => s.session_id);
  await page.route(`**/api/joint/${sidA}/comments*`, async route => {
    if (stalledGet) return route.continue();
    stalledGet = true;
    await staleGate;
    return route.fulfill({
      status: 200, contentType: 'application/json',
      body: JSON.stringify({
        session_id: sidA, revision: 999,
        comments: [{ comment_id: 9999, author: 'muse', state: null, request_id: null, revision: 999,
          batch_id: 'stale', delivery: 99, media_start_ms: 0, media_end_ms: 0, received_at: '',
          text: 'STALE_FROM_A', truncated: false, session_id: sidA }],
        updates: [], missed: 0, oldest_id: 9999, latest_id: 9999,
      }),
    });
  });
  await page.route('**/api/joint/comment', async route => {
    if (stalledPost) return route.continue();
    stalledPost = true;
    await stalePostGate;
    return route.fulfill({
      status: 202, contentType: 'application/json',
      body: JSON.stringify({
        duplicate: false,
        comment: {
          comment_id: 8888, session_id: sidA, author: 'user', state: 'queued',
          request_id: '0'.repeat(32), revision: 888, batch_id: null, delivery: null,
          media_start_ms: 0, media_end_ms: 0, received_at: '', text: 'STALE_POST_A', truncated: false,
        },
      }),
    });
  });
  await page.fill('#commentInput', '切替後も残る下書き');
  await page.click('#commentSend'); // in-flight POST on session A
  await page.waitForTimeout(1200); // ensure A's GET /comments is also in-flight and stalled
  assert.equal(stalledGet, true, 'expected A GET /comments to be stalled');
  assert.equal(stalledPost, true, 'expected A POST /comment to be stalled');
  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止');
  await waitReadyVideo(page); // creates session B
  const sidB = await page.evaluate(() => s.session_id);
  assert.notEqual(sidA, sidB);
  assert.equal(await page.inputValue('#commentInput'), '切替後も残る下書き');
  // Re-open session A (A -> B -> A)
  await page.evaluate(sid => fetch('/__scenario/force_next_sid', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ session_id: sid }),
  }), sidA);
  await waitReadyVideo(page);
  const sidA2 = await page.evaluate(() => s.session_id);
  assert.equal(sidA2, sidA);
  assert.equal(await page.inputValue('#commentInput'), '切替後も残る下書き');
  releaseStale();
  releaseStalePost();
  await page.waitForTimeout(500);
  assert.ok(!(await page.textContent('#comments')).includes('STALE_FROM_A'), 'stale A comment must not enter A2');
  assert.equal(await page.inputValue('#commentInput'), '切替後も残る下書き', 'stale A POST must not clear draft in A2');
  await page.unroute(`**/api/joint/${sidA}/comments*`);
  await page.unroute('**/api/joint/comment');

  // W12: Legacy (404 caps), missing user_comment_chars, Monitor mode -> composer hidden
  const pLegacy = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await pLegacy.route('**/api/joint/capabilities', r => r.fulfill({ status: 404, body: '{}' }));
  await pLegacy.goto(baseUrl);
  await pLegacy.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  await pLegacy.waitForTimeout(300);
  assert.equal(await pLegacy.evaluate(() => document.getElementById('commentComposer').hidden), true);
  await pLegacy.close();

  const pNoLimit = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await pNoLimit.route('**/api/joint/capabilities', r => r.fulfill({
    status: 200, contentType: 'application/json',
    body: JSON.stringify({
      protocol: 'agenttheater/1', joint_available: true, adapters: { mock: true, muse: false },
      commentary_modes: ['natural'], commentary_styles: ['per_scene'], kinds: ['other'],
      limits: { viewing_id: 120, title: 120, episode: 40, genre: 40, request_bytes: 4096, comments: 500, comment_chars: 1000 },
    }),
  }));
  await pNoLimit.goto(baseUrl);
  await pNoLimit.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  await pNoLimit.waitForTimeout(300);
  assert.equal(await pNoLimit.evaluate(() => document.getElementById('commentComposer').hidden), true);
  await pNoLimit.close();

  const pMon = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await pMon.goto(baseUrl + '#' + 'a'.repeat(32));
  await pMon.waitForTimeout(300);
  assert.equal(await pMon.evaluate(() => document.getElementById('commentComposer').hidden), true);
  await pMon.close();

  // Mobile-width viewport check (900px breakpoint)
  const pSmall = await browser.newPage({ viewport: { width: 760, height: 900 } });
  await pSmall.goto(baseUrl);
  await pSmall.waitForFunction(() => !document.getElementById('commentComposer').hidden);
  await shot(pSmall, '05-narrow-viewport.png');
  await pSmall.close();

  assert.deepEqual(errors, [], 'unexpected pageerrors: ' + errors.join('\n'));
  await ctx.close();
  console.log('PASS W01-W12 Contract Suite');
}

async function runPlayerOnlySuite(browser) {
  const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
  await page.goto(baseUrl);
  await page.waitForFunction(() => document.getElementById('net')?.textContent === '接続済み');
  await page.waitForTimeout(400);
  assert.equal(await page.evaluate(() => document.getElementById('commentComposer').hidden), true);
  await page.close();
  console.log('PASS Real Binary Player-Only Suite');
}

async function runMockBinarySuite(browser) {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const posts = [];
  page.on('request', req => {
    if (req.url().endsWith('/api/joint/comment') && req.method() === 'POST') {
      posts.push(JSON.parse(req.postData() || '{}'));
    }
  });
  await page.goto(baseUrl);
  await page.waitForFunction(() => !document.getElementById('commentComposer').hidden);
  await waitReadyVideo(page);
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await page.click('#begin');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞中', { timeout: 25000 });
  await page.fill('#commentInput', '実バイナリMockでのコメント確認');
  await page.focus('#commentInput');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.querySelector('#comments .comment-card--user .comment-state')?.textContent === '送信済み', { timeout: 20000 });
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('モック応答です'), { timeout: 20000 });
  assert.equal(posts.length, 1);
  assert.equal(posts[0].target, null);
  assert.deepEqual(errors, []);
  await shot(page, '06-real-binary-mock.png');

  // AT-03: Wait for real binary Mock viewing to reach Completed, send comment, then stop via #stop
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞終了', { timeout: 25000 });
  assert.equal(await page.isDisabled('#stop'), false, 'AT-03 real binary #stop must be enabled when completed');
  await page.fill('#commentInput', '視聴完了後のMockコメント');
  assert.equal(await page.isDisabled('#commentSend'), false, 'AT-03 real binary #commentSend must be enabled when completed');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('視聴完了後のMockコメント'), { timeout: 15000 });
  await page.click('#stop');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '共同鑑賞停止', { timeout: 15000 });
  await page.fill('#commentInput', '停止後送信不可');
  assert.equal(await page.isDisabled('#commentSend'), true, 'AT-03 #commentSend must be disabled after stopping completed session');
  await page.close();
  console.log('PASS Real Binary Mock Suite');
}

async function runFakeSdkSuite(browser) {
  const UUID = '00000000-0000-4000-8000-000000000002';
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto(baseUrl);
  await page.waitForFunction(() => !document.getElementById('commentComposer').hidden);
  await waitReadyVideo(page);
  await approveTarget(page, UUID);
  await page.waitForFunction(() => !document.getElementById('begin').disabled);
  await setSdkMode('mode', 'ack');
  await setSdkMode('comment-mode', 'reply');
  await page.click('#begin');
  await page.waitForFunction(() => {
    const t = document.getElementById('phase').textContent;
    return ['共同鑑賞中', '解析遅延', 'Museの応答待ち', 'コメント送信中'].includes(t);
  }, { timeout: 25000 }).catch(async err => {
    const diag = await page.evaluate(() => ({
      phase: document.getElementById('phase')?.textContent,
      connMode: document.getElementById('connMode')?.textContent,
      jointError: document.getElementById('jointError')?.textContent,
      error: document.getElementById('error')?.textContent,
      mode: document.getElementById('mode')?.textContent,
      vPaused: v?.paused,
      vTime: v?.currentTime,
    }));
    console.error('FAKE_SDK_START_DIAG', JSON.stringify(diag));
    throw err;
  });

  // 1. reply
  await page.fill('#commentInput', '偽SDKへこんにちは');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('そうだね'), { timeout: 20000 });
  assert.equal(await page.textContent('#comments .comment-card--user:first-of-type .comment-state'), '送信済み');

  // 2. silence (empty comment-mode)
  await setSdkMode('comment-mode', '');
  await page.fill('#commentInput', '沈黙テスト');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => {
    const cards = [...document.querySelectorAll('#comments .comment-card--user')];
    return cards.some(c => c.textContent.includes('沈黙テスト') && c.querySelector('.comment-state')?.textContent === '送信済み');
  }, { timeout: 20000 });
  assert.equal(await page.evaluate(() => document.getElementById('commentError').hidden), true);

  // 3. partial (exit 3)
  await setSdkMode('comment-mode', 'partial');
  await page.fill('#commentInput', '途中応答テスト');
  await page.keyboard.press('Control+Enter');
  await page.waitForFunction(() => document.getElementById('comments').textContent.includes('途中まで'), { timeout: 20000 });
  await shot(page, '07-real-binary-fake-sdk-reply.png');

  // 4. fail (exit 1) -> Unknown + quarantine + no restore button + draft preserved
  await setSdkMode('comment-mode', 'fail');
  await page.fill('#commentInput', '失敗する発言');
  await page.keyboard.press('Control+Enter');
  await page.fill('#commentInput', '隔離後に残る下書き');
  await page.waitForFunction(() => document.getElementById('phase').textContent === '配送不明', { timeout: 20000 });
  await page.waitForFunction(() => {
    const cards = [...document.querySelectorAll('#comments .comment-card--user')];
    return cards.some(c => c.textContent.includes('失敗する発言') &&
      c.querySelector('.comment-state')?.textContent.includes('届いたか不明'));
  }, { timeout: 20000 });
  const unknownButtons = await page.evaluate(() => {
    const cards = [...document.querySelectorAll('#comments .comment-card--user')];
    const target = cards.find(c => c.textContent.includes('失敗する発言'));
    return target ? target.querySelectorAll('button').length : -1;
  });
  assert.equal(unknownButtons, 0, 'unknown card must not render restore/resend button');
  assert.equal(await page.isDisabled('#commentSend'), true);
  assert.equal(await page.inputValue('#commentInput'), '隔離後に残る下書き');
  assert.match(await page.textContent('#commentStatusNote'), /配送結果が不明/);
  await shot(page, '08-real-binary-fake-sdk-unknown.png', true);

  assert.deepEqual(errors, []);
  await page.close();
  console.log('PASS Real Binary Fake-SDK Suite');
}

(async () => {
  const browser = await chromium.launch({
    headless: true,
    args: ['--autoplay-policy=no-user-gesture-required'],
  });
  try {
    if (mode === 'contract') await runContractSuite(browser);
    else if (mode === 'player-only') await runPlayerOnlySuite(browser);
    else if (mode === 'mock') await runMockBinarySuite(browser);
    else if (mode === 'fake-sdk') await runFakeSdkSuite(browser);
    else throw new Error('unknown mode: ' + mode);
  } finally {
    await browser.close();
  }
})().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
