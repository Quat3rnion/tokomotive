// Run after cargo build. Uses only a new local database and a mock Provider.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { chromium } = require('playwright-core');

async function main() {
  const scratch = process.env.TMPDIR;
  assert.ok(scratch, 'Set TMPDIR to the test fixture directory');
  fs.mkdirSync(scratch, { recursive: true });
  const dir = fs.mkdtempSync(path.join(scratch, 'browser-'));
  const mock = http.createServer((req, res) => {
    req.resume();
    req.on('end', () => {
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify({ model: 'test-model', choices: [], usage: { prompt_tokens: 12, completion_tokens: 7 } }));
    });
  });
  await new Promise(resolve => mock.listen(0, '127.0.0.1', resolve));
  const reserve = http.createServer();
  await new Promise(resolve => reserve.listen(0, '127.0.0.1', resolve));
  const port = reserve.address().port;
  await new Promise(resolve => reserve.close(resolve));
  const config = path.join(dir, 'seed.toml');
  fs.writeFileSync(config, `[server]\n[[providers]]\nname='mock'\nkind='openai'\nbase_url='http://127.0.0.1:${mock.address().port}'\napi_key='private-upstream-key'\n[[users]]\nname='alice'\nkeys=['sk-browser']\n`);
  const log = fs.openSync(path.join(dir, 'server.log'), 'w');
  const env = { ...process.env, TMPDIR: dir, TOKIO_WORKER_THREADS: '4' };
  for (const key of ['TOKOMOTIVE_CONFIG', 'TOKOMOTIVE_ADMIN_PASSWORD', 'TOKOMOTIVE_SECRET_KEY', 'TOKOMOTIVE_METRICS_TOKEN']) { delete env[key]; }
  const server = spawn(path.resolve('target/debug/tokomotive'), ['--config', config, '--listen', `127.0.0.1:${port}`, '--database', `sqlite://${dir}/db`], { env, stdio: ['ignore', log, log] });
  let browser;
  try {
    browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH || `${process.env.HOME}/.cache/ms-playwright/chromium-1248/chrome-linux64/chrome`, headless: true });
    const context = await browser.newContext({ reducedMotion: 'reduce' });
    const base = `http://127.0.0.1:${port}`;
    const readyBy = Date.now() + 120000;
    for (;;) {
      assert.equal(server.exitCode, null, fs.readFileSync(path.join(dir, 'server.log'), 'utf8'));
      try { if ((await context.request.get(`${base}/healthz`, { timeout: 1000 })).ok()) { break; } } catch (e) { if (Date.now() > readyBy) { throw e; } }
      await new Promise(resolve => setTimeout(resolve, 200));
    }
    const setup = await context.request.post(`${base}/setup`, { form: { username: 'owner', password: 'browser-password', mode: 'full' }, maxRedirects: 0 });
    assert.equal(setup.status(), 303);
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    page.on('console', m => { if (m.type() === 'error') { errors.push(m.text()); } });
    const count = () => page.locator('#ledger-rows > tr[id^="e"]').count();
    const send = async () => {
      const r = await context.request.post(`${base}/v1/chat/completions`, { headers: { authorization: 'Bearer sk-browser' }, data: { model: 'mock/test-model', messages: [] } });
      assert.equal(r.status(), 200, await r.text());
    };
    const waitRows = n => page.waitForFunction(n => document.querySelectorAll('#ledger-rows > tr[id^="e"]').length === n, n);
    await page.goto(`${base}/admin/ledger`);
    assert.equal(await page.locator('#ledger-live').getAttribute('aria-pressed'), 'false');
    await page.click('#ledger-live');
    await page.waitForFunction(() => document.getElementById('ledger-live-status').textContent.startsWith('Live,'));
    // Pause before the first event: resume must use the page's initial cursor.
    await page.click('#ledger-pause');
    await send();
    await page.waitForTimeout(150);
    assert.equal(await count(), 0);
    await page.click('#ledger-pause');
    await waitRows(1);
    await page.locator('#ledger-rows > tr[id^="e"] button[data-toggle]').first().click();
    assert.equal(await page.locator('#ledger-rows > tr.edit-row').first().isVisible(), true);
    await page.click('#ledger-pause');
    await send();
    await page.waitForTimeout(150);
    assert.equal(await count(), 1);
    await page.click('#ledger-pause');
    await waitRows(2);
    await page.click('[data-theme-set="light"]');
    assert.equal(await page.locator('html').getAttribute('data-theme'), 'light');
    await send();
    await waitRows(3);
    // Real committed requests exercise the 200-entry cap and paired Details removal.
    for (let i = 0; i < 201; i += 1) { await send(); }
    await waitRows(200);
    await page.waitForFunction(() => document.querySelector('#ledger-rows > tr[id^="e"]').id === 'e204');
    assert.equal(await page.locator('#ledger-rows > tr.edit-row').count(), 200);
    await page.reload();
    assert.equal(await page.locator('#ledger-live').getAttribute('aria-pressed'), 'true');
    await page.click('#ledger-live');
    await page.reload();
    assert.equal(await page.locator('#ledger-live').getAttribute('aria-pressed'), 'false');
    const status = text => page.waitForFunction(t => document.getElementById('ledger-live-status').textContent.startsWith(t), text);
    const top = () => page.locator('#ledger-rows > tr[id^="e"]').first();
    // A full page: the older-page link starts after the last row that stays.
    await page.goto(`${base}/admin/ledger?limit=200`);
    await page.click('#ledger-live');
    await status('Live,');
    await send();
    await page.waitForFunction(() => document.querySelector('#ledger-rows > tr[id^="e"]').id === 'e205');
    assert.equal(await count(), 200);
    assert.equal(await page.locator('nav.pager a[rel="next"]').getAttribute('href'), '/admin/ledger?limit=200&before=6');
    assert.equal(await page.locator('nav.pager span').textContent(), 'Showing 200');
    // A page without a pager gets one at the first eviction.
    await page.evaluate(() => document.querySelector('nav.pager').remove());
    await send();
    await page.waitForFunction(() => document.querySelector('nav.pager a[rel="next"]')?.getAttribute('href') === '/admin/ledger?limit=200&before=7');
    // A restore from the back-forward cache connects again.
    await page.evaluate(() => {
      window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }));
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
    });
    await send();
    await page.waitForFunction(() => document.querySelector('#ledger-rows > tr[id^="e"]').id === 'e207');
    // Late flags replace the row and keep its Details open.
    assert.equal((await context.request.post(`${base}/admin/keys/1/capture`, { form: { enabled: 'on' }, maxRedirects: 0 })).status(), 303);
    await send();
    await page.waitForFunction(() => document.querySelector('#ledger-rows > tr[id^="e"] td.flags').textContent.includes('captured'));
    await top().locator('button[data-toggle]').click();
    assert.equal(await page.locator('#d208').isVisible(), true);
    await top().locator('button[data-toggle]').click();
    assert.equal(await page.locator('#d208').isVisible(), false);
    // A switch to Simple Mode renders the page again, with its columns.
    assert.equal((await context.request.post(`${base}/admin/settings/mode`, { form: { mode: 'simple' }, maxRedirects: 0 })).status(), 303);
    await send();
    await page.waitForFunction(() => document.querySelectorAll('table.ledger thead th').length === 8);
    await status('Live,');
    assert.deepEqual(await page.locator('#ledger-rows > tr[id^="e"]').evaluateAll(rows => [...new Set(rows.map(r => r.cells.length))]), [8]);
    assert.deepEqual(errors, []);
    // A fifth Live tab gets 429: the source closes and does not retry.
    await page.click('#ledger-live');
    const holder = await context.newPage();
    await holder.goto(`${base}/admin/ledger`);
    await holder.evaluate(() => {
      window.held = [1, 2, 3, 4].map(() => new EventSource('/admin/ledger/live'));
      return Promise.all(window.held.map(s => new Promise(resolve => { s.onopen = resolve; })));
    });
    await page.click('#ledger-live');
    await status('Live stopped.');
    assert.equal(await page.locator('#ledger-retry').isVisible(), true);
    await holder.close();
    await page.waitForTimeout(500);
    await page.click('#ledger-retry');
    await status('Live,');
    assert.equal(await page.locator('#ledger-retry').isVisible(), false);
    assert.ok(errors.every(e => e.includes('429')), errors.join('\n'));
    console.log('PASS live Ledger: toggle, pause/resume (including before first event), rows, Details, 200-entry cap, pager, restore, late flags, mode switch, stopped stream, theme, persistence, no console errors.');
  } finally {
    if (browser) { await browser.close(); }
    server.kill('SIGTERM');
    await new Promise(resolve => server.exitCode !== null ? resolve() : server.once('exit', resolve));
    mock.closeAllConnections();
    await new Promise(resolve => mock.close(resolve));
    fs.closeSync(log);
    console.log(`Browser check data: ${dir}`);
  }
}
main().catch(e => { console.error(e); process.exitCode = 1; });
