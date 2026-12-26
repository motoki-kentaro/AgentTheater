// Plays the R5A clip in Chromium on request of crates/audio-worker/tests/browser.rs.
// Commands arrive as lines on stdin, answers leave as JSON lines on stdout.
const {chromium} = require('playwright');
const lines = require('readline').createInterface({input: process.stdin});
(async () => {
  const browser = await chromium.launch({args: ['--autoplay-policy=no-user-gesture-required']});
  const page = await browser.newPage();
  page.setDefaultTimeout(10000);
  // Notifications sent together may arrive in the other order; the server refuses the older one.
  page.on('response', r => {
    if (!r.url().endsWith('/playback') || r.ok()) return;
    const p = JSON.parse(r.request().postData());
    console.error(`refused ${r.status()}: ${p.sequence_number} ${p.event_type} ${p.current_time_ms}`);
  });
  await page.goto(process.argv[2]);
  await page.click('#fileTrigger');
  await page.dblclick('.file-row');
  await page.waitForFunction(() => v.readyState >= 2);
  const state = () => page.evaluate(() => {
    const c = document.createElement('canvas');
    c.width = 64; c.height = 36;
    const x = c.getContext('2d');
    x.drawImage(v, 0, 0, 64, 36);
    // Brightness encodes the frame number.
    return {session: s.session_id, at: Math.round(v.currentTime * 1000), epoch: s.epoch,
      duration: Math.round(v.duration * 1000), ended: v.ended, paused: v.paused,
      luma: x.getImageData(32, 18, 1, 1).data[0], state: s.view.state};
  });
  const commands = {
    state: async () => {},
    play: () => page.evaluate(() => v.play()),
    pause: () => page.evaluate(() => v.pause()),
    seek: t => page.evaluate(t => new Promise(done => {
      v.addEventListener('seeked', () => setTimeout(done, 150), {once: true});
      v.currentTime = t / 1000;
    }), +t),
    // Dragging the seek bar: no seek waits for the one before.
    rush: t => page.evaluate(async t => {
      for (let i = 0; i < 12; i++) {
        v.currentTime = 5 + i * 7 % 30;
        await new Promise(done => setTimeout(done, 10 + i % 3 * 40));
      }
      await new Promise(done => {
        v.addEventListener('seeked', () => setTimeout(done, 150), {once: true});
        v.currentTime = t / 1000;
      });
    }, +t),
    // The page keeps playing while its notifications are lost.
    offline: () => page.route('**/playback', r => r.abort()),
    online: () => page.unroute('**/playback'),
  };
  console.log(JSON.stringify(await state()));
  for await (const line of lines) {
    const [name, arg] = line.split(' ');
    await commands[name](arg);
    console.log(JSON.stringify(await state()));
  }
  await browser.close();
})().catch(e => { console.error(e); process.exit(1); });
