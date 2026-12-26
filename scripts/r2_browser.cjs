const {chromium} = require('playwright');
(async () => {
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    page.setDefaultTimeout(10000);
    page.on('pageerror', e => console.error(e));
    await page.goto(process.argv[2]);
    await page.click('#fileTrigger');
    await page.click('.folder-btn');
    await page.dblclick('.file-row');
    await page.waitForFunction(() => document.querySelector('video').readyState >= 1);
    await page.evaluate(() => document.querySelector('video').play());
    await page.waitForFunction(() => s.view.watched.length && v.currentTime > 1);
    await page.evaluate(() => { v.currentTime = 6; });
    await page.waitForFunction(() => s.view.last.playback_epoch > 0 && v.currentTime > 6.5 &&
      s.view.watched.length && s.view.watched.every(([a]) => a >= 5900));
    console.log('PASS Chromium UI playback and seek', await page.evaluate(() => s.view.watched));
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });
