// Browser checks for the shared scripts of base.html and overview.html.
// Run by the ignored test `browser_scripts` in audit_shell.rs.
const assert = require('node:assert/strict');
const { chromium } = require('playwright-core');

const [base, cookie] = process.argv.slice(2);
const [name, value] = cookie.split('=');
const failures = [];

async function main() {
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_PATH || `${process.env.HOME}/.cache/ms-playwright/chromium-1248/chrome-linux64/chrome`,
    headless: true,
  });
  const context = await browser.newContext({ reducedMotion: 'reduce' });
  await context.addCookies([{ name, value, url: `${base}/admin` }]);

  const check = async (title, path, run, prepare) => {
    const page = await context.newPage();
    page.setDefaultTimeout(5000);
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    try {
      if (prepare) await prepare(page);
      await page.goto(`${base}${path}`);
      await run(page);
      assert.deepEqual(errors, []);
      console.log(`ok ${title}`);
    } catch (error) {
      failures.push(title);
      console.log(`FAIL ${title}: ${error.message.split('\n').slice(0, 6).join(' | ')}`);
    }
    await page.close();
  };

  const listed = page => page.locator('.cb-pop:not([hidden]) li[role=option]');
  const leave = async page => {
    await page.evaluate(() => document.activeElement.blur());
    await page.waitForTimeout(100);
  };

  await check('S02 blur keeps an explicit choice', '/admin/keys', async page => {
    const input = page.locator('#key-user');
    for (const pick of ['alice', 'Alice']) {
      await input.fill('');
      await input.pressSequentially('ali');
      await page.waitForFunction(() => document.querySelectorAll('.cb-pop:not([hidden]) li[role=option]').length === 2);
      await listed(page).locator(`xpath=self::*[@data-value="${pick}"]`).click();
      await leave(page);
      assert.equal(await input.inputValue(), pick);
      await input.focus();
      await page.waitForTimeout(400);
      await leave(page);
      assert.equal(await input.inputValue(), pick);
    }
    // Two names match in another case: do not guess.
    await input.fill('ALICE');
    await page.waitForTimeout(500);
    await leave(page);
    assert.equal(await input.inputValue(), 'ALICE');
    // Exactly one match: use the listed name.
    await input.focus();
    await input.fill('BOB');
    await page.waitForTimeout(500);
    await leave(page);
    assert.equal(await input.inputValue(), 'Bob');
  });

  await check('S03 Enter never takes a stale option', '/admin/keys', async page => {
    const input = page.locator('#key-user');
    await input.pressSequentially('bo');
    await page.waitForFunction(() => document.querySelector('.cb-pop:not([hidden]) li[aria-selected=true]')?.dataset.value === 'Bob');
    await input.fill('ali');
    await input.press('Enter');
    assert.equal(await input.inputValue(), 'ali');
    // The load that Enter started offers results for the new query.
    await page.waitForFunction(() => /alice/i.test(document.querySelector('.cb-pop:not([hidden]) li[aria-selected=true]')?.dataset.value || ''));
    await input.press('Enter');
    assert.match(await input.inputValue(), /^alice$/i);
  });

  await check('A06 no Provider ids before a Provider', '/admin/models', async page => {
    const urls = [];
    page.on('request', request => { if (request.url().includes('/admin/search/models')) urls.push(request.url()); });
    await page.locator('#new-name').pressSequentially('gpt');
    await page.waitForTimeout(600);
    assert.deepEqual(urls, []);
    assert.match(await page.locator('.cb-pop:not([hidden]) .cb-note').innerText(), /Choose a Provider/);
  });

  await check('S19 editing drops the error description', '/admin/users', async page => {
    await page.evaluate(() => {
      const input = document.querySelector('#new-name, input[name=name]');
      input.setAttribute('aria-describedby', 'own-hint');
      const form = input.closest('form');
      const slot = form.querySelector('.form-error');
      slot.innerHTML = '<p data-field="name">Wrong name.</p>';
      document.body.dispatchEvent(new CustomEvent('htmx:afterSettle', { bubbles: true, detail: { target: slot, xhr: { status: 400 } } }));
      window.marked = input.getAttribute('aria-describedby');
      input.dispatchEvent(new Event('input', { bubbles: true }));
      window.after = [input.getAttribute('aria-describedby'), input.hasAttribute('aria-invalid')];
    });
    assert.match(await page.evaluate(() => window.marked), /^own-hint form-error-\d+$/);
    assert.deepEqual(await page.evaluate(() => window.after), ['own-hint', false]);
  });

  await check('S20 multi picker counts', '/admin/users', async page => {
    const names = ['ops', ...Array.from({ length: 25 }, (_, i) => `team-${String(i).padStart(2, '0')}`)];
    const open = async (id, chosen) => {
      await page.evaluate(([id, chosen]) => {
        const span = document.createElement('span');
        span.className = 'cb';
        Object.assign(span.dataset, { picker: 'multi', strict: '', kind: 'teams', endpoint: '/admin/search/teams' });
        const input = document.createElement('input');
        input.id = id;
        input.name = id;
        input.value = chosen.join(', ');
        span.append(input);
        document.querySelector('main').prepend(span);
        window.toko.pickers(span);
      }, [id, chosen]);
      await page.locator(`#${id}`).focus();
      await page.waitForTimeout(500);
      const note = await page.locator('.cb-pop:not([hidden]) .cb-note').innerText();
      await leave(page);
      return note;
    };
    assert.equal(await open('some', names.slice(0, 5)), 'Showing 15 of 26. Type to search 6 more.');
    assert.equal(await open('all', names.slice(0, 20)), 'All 20 listed choices are selected. Type to search 6 more.');
  });

  await check('S21 opened details name their scroll region', '/admin/users', async page => {
    await page.evaluate(() => {
      document.querySelector('main').insertAdjacentHTML('afterbegin', `
        <details id="wide"><summary>Wide</summary><div class="scroll" style="width:100px;overflow:auto"><table style="width:900px"><caption>Wide data</caption></table></div></details>
        <details id="tall"><summary>Tall</summary><div class="scroll" style="max-height:40px;overflow:auto"><div style="height:300px">x</div></div></details>`);
    });
    for (const id of ['wide', 'tall']) {
      await page.locator(`#${id} summary`).click();
      await page.locator(`#${id} .scroll[role=region][tabindex="0"]`).waitFor();
    }
    assert.match(await page.locator('#wide .scroll').getAttribute('aria-label'), /Wide data/);
  });

  await check('S23 auto-refresh without localStorage', '/admin', async page => {
    assert.equal(await page.evaluate(() => typeof window.tokoAutoRefresh), 'function');
    await page.locator('#auto-refresh').check();
  }, page => page.addInitScript(() => {
    Object.defineProperty(window, 'localStorage', { get() { throw new Error('blocked'); } });
  }));

  await check('S09 refresh updates the checklist', '/admin', async page => {
    await page.evaluate(() => { document.getElementById('setup-steps').textContent = 'stale'; });
    await page.getByRole('button', { name: 'Refresh' }).click();
    await page.locator('#setup-steps .checklist').waitFor();
    assert.equal(await page.locator('#live').count(), 1);
    assert.equal(await page.locator('#setup-steps').count(), 1);
  });

  await check('S10 a refresh error is shown', '/admin', async page => {
    await page.route('**/admin?range=*', route => route.continue({ url: `${base}/admin/no-such-page` }));
    await page.getByRole('button', { name: 'Refresh' }).click();
    await page.locator('main .form-error p').waitFor();
    assert.match(await page.locator('main .form-error').innerText(), /No dashboard page/);
    assert.equal(await page.locator('#live .stats').count(), 1);
  });

  await check('V1-16 the current nav item is in view', '/admin/settings', async page => {
    const visible = () => page.evaluate(() => {
      const link = document.querySelector('header nav a[aria-current]').getBoundingClientRect();
      const nav = document.querySelector('header nav').getBoundingClientRect();
      return link.left >= nav.left - 1 && link.right <= nav.right + 1 && window.scrollY === 0;
    });
    assert.ok(await visible());
    await page.evaluate(() => {
      document.querySelector('header nav').scrollLeft = 0;
      htmx.trigger(document.body, 'htmx:load', { elt: document.body });
    });
    assert.ok(await visible());
  }, page => page.setViewportSize({ width: 560, height: 700 }));

  await browser.close();
  assert.deepEqual(failures, []);
}

main().catch(error => {
  console.error(error.message);
  process.exit(1);
});
