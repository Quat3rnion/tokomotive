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

  // A synthetic fragment that the shared scripts enhance like swapped content.
  const load = (page, html) => page.evaluate(html => {
    const box = document.createElement('div');
    box.innerHTML = html;
    document.querySelector('main').prepend(box);
    htmx.process(box);
    htmx.trigger(box, 'htmx:load');
    window.toko.pickers(box);
  }, html);
  // Count the POSTs and hold each one, so that the page stays in place.
  const holdPosts = async (page, sent, pattern = '**/admin/**') => {
    await page.route(pattern, route => {
      if (route.request().method() !== 'POST') return route.fallback();
      sent.push(route.request().url());
    });
  };

  await check('V2-9 every submit button is disabled during a request', '/admin/users', async page => {
    const sent = [];
    await holdPosts(page, sent);
    await load(page, `<form id="busy" method="post" action="/admin/busy">
      <button type="button">Remove chip</button><button>Save</button><button name="other">Other</button></form>`);
    await page.locator('#busy button', { hasText: 'Save' }).dblclick();
    await page.waitForTimeout(200);
    assert.deepEqual(await page.locator('#busy button').evaluateAll(all => all.map(b => b.disabled)), [false, true, true]);
    assert.equal(sent.length, 1);
  });

  await check('V5-21 focus returns to the button after a fragment swap', '/admin/users', async page => {
    await page.route('**/admin/stub-test', route => route.fulfill({ contentType: 'text/html', body: '<p>Passed.</p>' }));
    await load(page, `<form method="post" action="/admin/stub-test" hx-post="/admin/stub-test" hx-target="#stub-out" hx-swap="innerHTML">
      <button id="stub-run">Test</button></form><div id="stub-out"></div>`);
    await page.locator('#stub-run').click();
    await page.locator('#stub-out p').waitFor();
    await page.waitForTimeout(100);
    assert.equal(await page.evaluate(() => document.activeElement.id), 'stub-run');
  });

  await check('V5-08 editing the marked field removes its error', '/admin/users', async page => {
    await load(page, `<form id="err" method="post" action="/admin/x"><div class="field"><input name="title"></div>
      <button>Save</button><div class="form-error" role="alert" tabindex="-1"></div></form>`);
    const state = await page.evaluate(() => {
      const form = document.getElementById('err');
      const slot = form.querySelector('.form-error');
      slot.innerHTML = '<p data-field="title">Wrong title.</p>';
      document.body.dispatchEvent(new CustomEvent('htmx:afterSettle', { bubbles: true, detail: { target: slot, xhr: { status: 400 } } }));
      const moved = slot !== form.lastElementChild;
      form.elements.title.dispatchEvent(new Event('input', { bubbles: true }));
      return [moved, slot.textContent, slot === form.lastElementChild];
    });
    assert.deepEqual(state, [true, '', true]);
  });

  await check('V2-8 a swapped scroll box is a named region', '/admin/users', async page => {
    await page.evaluate(() => {
      document.querySelector('main').insertAdjacentHTML('afterbegin',
        '<div id="swapped" class="scroll" style="width:100px"><table style="width:900px"><caption>Swapped</caption></table></div>');
      htmx.trigger(document.getElementById('swapped'), 'htmx:load');
    });
    assert.equal(await page.locator('#swapped').getAttribute('role'), 'region');
    assert.equal(await page.locator('#swapped').getAttribute('tabindex'), '0');
  });

  // The popup of `input` is inside the viewport and inside its scroll box.
  const popupVisible = input => input.evaluate(input => {
    const pop = input.closest('.cb').querySelector('.cb-pop').getBoundingClientRect();
    const box = input.closest('.scroll');
    const clip = box && getComputedStyle(box).overflowY !== 'visible' ? box.getBoundingClientRect() : null;
    return {
      inView: pop.top >= -1 && pop.bottom <= window.innerHeight + 1,
      unclipped: !clip || (pop.top >= clip.top - 1 && pop.bottom <= clip.bottom + 1),
    };
  });
  const manyOptions = page => page.route('**/admin/mcp/search*', route => route.fulfill({
    contentType: 'text/html',
    body: Array.from({ length: 20 }, (_, i) => `<li role="option" data-value="s/t${i}">s/t${i}</li>`).join(''),
  }));

  await check('V2-13 a popup near the bottom of the viewport opens upward', '/admin/users', async page => {
    await page.evaluate(() => {
      document.querySelector('main').insertAdjacentHTML('beforeend',
        '<div style="height:900px"></div><span class="cb" data-picker="multi" data-strict data-endpoint="/admin/mcp/search"><input id="low" name="low"></span><div style="height:900px"></div>');
      window.toko.pickers(document.querySelector('main'));
      const input = document.getElementById('low');
      window.scrollTo(0, window.scrollY + input.getBoundingClientRect().bottom - window.innerHeight + 10);
      input.focus({ preventScroll: true });
      input.click();
    });
    const input = page.locator('#low');
    await page.locator('.cb-pop:not([hidden]) li[role=option]').first().waitFor();
    assert.deepEqual(await popupVisible(input), { inView: true, unclipped: true });
    const above = await input.evaluate(i => i.closest('.cb').querySelector('.cb-pop').getBoundingClientRect().bottom <= i.getBoundingClientRect().top);
    assert.ok(above, 'the popup is above the field');
  }, manyOptions);

  await check('V4-05 the MCP picker of the last Keys row is not clipped', '/admin/keys', async page => {
    await page.locator('button[aria-label^="Edit key"]').last().click();
    const input = page.locator('tr.edit-row:not([hidden]) input[id$="-mcp-allow"]');
    await input.evaluate(i => i.scrollIntoView({ block: 'end' }));
    await input.click();
    await page.locator('.cb-pop:not([hidden]) li[role=option]').first().waitFor();
    assert.deepEqual(await popupVisible(input), { inView: true, unclipped: true });
  }, manyOptions);

  await check('V2-14 a save asks before it discards other edits', '/admin/users', async page => {
    const sent = [];
    const asked = [];
    let answer = false;
    page.on('dialog', dialog => { asked.push(dialog.message()); return answer ? dialog.accept() : dialog.dismiss(); });
    await holdPosts(page, sent);
    await load(page, `<form id="get" action="/admin/users"><input name="q"></form>
      <form id="try" method="post" action="/admin/x" hx-post="/admin/x" hx-target="#try-out"><input name="sample"><button>Test</button></form><div id="try-out"></div>
      <form id="one" method="post" action="/admin/one"><input name="a"><button>Save one</button></form>
      <form id="two" method="post" action="/admin/two"><span class="cb" data-picker="multi"><input name="fallbacks" value="m1"></span><button>Save two</button></form>`);
    const press = async name => {
      await page.getByRole('button', { name, exact: true }).click();
      await page.waitForTimeout(200);
    };
    // Searches, tests and the form's own edits do not count.
    await page.locator('#get input').fill('x');
    await page.locator('#try input').fill('x');
    await page.locator('#one input').fill('x');
    await press('Save one');
    assert.deepEqual([asked.length, sent.length], [0, 1]);
    // A removed chip is an edit; a test does not replace the page.
    await page.locator('#two .chip-x').click();
    await press('Test');
    assert.deepEqual([asked.length, sent.length], [0, 2]);
    await load(page, '<form id="three" method="post" action="/admin/three"><button>Save three</button></form>');
    await press('Save three');
    assert.deepEqual(asked, ['Other changes on this page are not saved. Save this form and discard them?']);
    assert.equal(sent.length, 2);
    answer = true;
    await press('Save three');
    assert.deepEqual([asked.length, sent.length], [2, 3]);
  });

  await check('V4-17 Cancel and Escape drop the edits of a row editor', '/admin/users', async page => {
    const asked = [];
    page.on('dialog', dialog => { asked.push(dialog.message()); return dialog.dismiss(); });
    const open = page.getByRole('button', { name: 'Edit User Alice', exact: true });
    const row = page.locator('tr.edit-row:not([hidden])');
    const name = row.locator('input[name=name]');
    const team = row.locator('input[name=team_name]');
    for (const close of ['Cancel', 'Escape']) {
      await open.click();
      await name.fill('changed');
      await team.fill('team-00');
      await name.focus();
      if (close === 'Cancel') await row.getByRole('button', { name: 'Cancel' }).click();
      else await name.press('Escape');
      assert.equal(await row.count(), 0, close);
      await open.click();
      assert.equal(await name.inputValue(), 'Alice', close);
      assert.equal(await team.inputValue(), 'ops', close);
      assert.ok(await team.evaluate(i => i.checkValidity()), close);
      await open.click();
    }
    // Chips come back as the server rendered them.
    await load(page, `<button type="button" data-toggle="edit-chips">Chips</button>
      <div id="edit-chips" hidden><form method="post" action="/admin/x"><span class="cb" data-picker="multi"><input name="fallbacks" value="m1, m2"></span></form></div>`);
    const chips = page.locator('#edit-chips .chip-text');
    await page.getByRole('button', { name: 'Chips' }).click();
    await page.locator('#edit-chips .chip-x').first().click();
    await page.getByRole('button', { name: 'Chips' }).click();
    await page.waitForTimeout(50);
    assert.deepEqual(await chips.allTextContents(), ['m1', 'm2']);
    assert.equal(await page.locator('#edit-chips input[role=combobox]').inputValue(), '');
  });

  await check('V4-22 "All MCP servers" hides the tool picker', '/admin/keys', async page => {
    await page.locator('button[aria-label^="Edit key"]').first().click();
    const row = page.locator('tr.edit-row:not([hidden])');
    const all = row.locator('input[name=mcp_all]');
    const picker = row.locator('input[id$="-mcp-allow"]');
    assert.ok(await picker.isVisible());
    await all.check();
    assert.ok(!(await picker.isVisible()));
    await row.getByRole('button', { name: 'Cancel' }).click();
    await page.locator('button[aria-label^="Edit key"]').first().click();
    assert.ok(await picker.isVisible(), 'visible again after Cancel');
  });

  await check('GH-09 an id picker shows the label and submits the id', '/admin/users', async page => {
    await load(page, `<form id="attach" method="post" action="/admin/x"><label for="vk">Virtual Key</label>
      <span class="cb" data-picker="single" data-strict data-kind="keys" data-id-value data-endpoint="/admin/search/keys">
      <select id="vk" name="key_id"><option value="">No Virtual Key</option><option value="7" selected>ci (sk-aa) - Alice</option></select></span>
      <button>Add attachment</button></form>`);
    const input = page.locator('#vk');
    const sent = () => page.evaluate(() => new FormData(document.getElementById('attach')).getAll('key_id'));
    const message = () => input.evaluate(i => i.validationMessage);
    await page.evaluate(() => document.addEventListener('toko-pick', e => { window.picked = e.detail; }));
    // The select keeps its choice.
    assert.deepEqual([await input.inputValue(), await sent()], ['ci (sk-aa) - Alice', ['7']]);
    await input.fill('');
    assert.deepEqual(await sent(), ['']);
    assert.equal(await message(), '');
    await input.click();
    await listed(page).filter({ hasText: 'prod (sk-bb) - Bob' }).click();
    assert.deepEqual([await input.inputValue(), await sent()], ['prod (sk-bb) - Bob', ['9']]);
    assert.deepEqual(await page.evaluate(() => window.picked), { value: '9', label: 'prod (sk-bb) - Bob' });
    // Text that is not a listed label submits nothing.
    await input.fill('9');
    assert.deepEqual(await sent(), ['']);
    assert.equal(await message(), 'Choose a Virtual Key from the list.');
    // A typed label in another case becomes the listed one.
    await input.fill('DEV (SK-CC) - BOB');
    await page.waitForTimeout(500);
    await leave(page);
    assert.deepEqual([await input.inputValue(), await sent()], ['dev (sk-cc) - Bob', ['11']]);
    // A reset goes back to the rendered choice.
    await page.evaluate(() => document.getElementById('attach').reset());
    await page.waitForTimeout(50);
    assert.deepEqual([await input.inputValue(), await sent(), await message()], ['ci (sk-aa) - Alice', ['7'], '']);
  }, page => page.route('**/admin/search/keys*', route => route.fulfill({
    contentType: 'text/html',
    body: [[9, 'prod (sk-bb) - Bob'], [11, 'dev (sk-cc) - Bob']]
      .map(([id, label]) => `<li role="option" data-value="${id}" data-label="${label}">${label}</li>`).join(''),
  })));

  await check('GH-09 choosing a key is an unsaved change', '/admin/users', async page => {
    const asked = [];
    page.on('dialog', dialog => { asked.push(dialog.message()); return dialog.dismiss(); });
    await load(page, `<form method="post" action="/admin/x"><span class="cb" data-picker="single" data-strict data-kind="keys" data-id-value data-endpoint="/admin/search/keys">
      <select aria-label="Virtual Key" name="key_id"><option value="">No Virtual Key</option></select></span></form>
      <form method="post" action="/admin/y"><button>Save other</button></form>`);
    await page.getByRole('combobox', { name: 'Virtual Key' }).click();
    await listed(page).first().click();
    await page.getByRole('button', { name: 'Save other' }).click();
    assert.equal(asked.length, 1);
  }, page => page.route('**/admin/search/keys*', route => route.fulfill({
    contentType: 'text/html', body: '<li role="option" data-value="9" data-label="prod">prod</li>',
  })));

  await check('V6-15 the header links to My account', '/admin/users', async page => {
    const link = page.locator('header .bar-end').getByRole('link', { name: 'My account' });
    for (const width of [1440, 1085, 390]) {
      await page.setViewportSize({ width, height: 800 });
      assert.ok(await link.isVisible());
      const layout = await page.evaluate(() => {
        const end = [...document.querySelector('.bar-end').children].map(x => x.getBoundingClientRect());
        return {
          oneLine: Math.max(...end.map(r => r.top)) < Math.min(...end.map(r => r.bottom)),
          fits: end.every(r => r.right <= document.documentElement.clientWidth),
          header: document.querySelector('header').offsetHeight,
        };
      });
      assert.ok(layout.oneLine && layout.fits, `${width}: ${JSON.stringify(layout)}`);
      if (width === 1440) assert.ok(layout.header < 60, `one header line at 1440: ${layout.header}`);
    }
    await link.click();
    await page.getByRole('heading', { name: 'My account' }).waitFor();
  });

  // Saves through the real forms: each returns to a #fragment far down a page.
  const saveAndArrive = async (page, button, target) => {
    await button.scrollIntoViewIfNeeded();
    await Promise.all([page.waitForEvent('load'), button.click()]);
    await page.waitForTimeout(500);
    const at = await page.evaluate(target => {
      const box = el => el.getBoundingClientRect();
      const header = document.querySelector('header');
      const under = getComputedStyle(header).position === 'sticky' ? box(header).bottom : 0;
      const flash = document.querySelector('.flash');
      const f = box(flash);
      const t = box(document.querySelector(target));
      return {
        flashVisible: f.top >= under && f.bottom <= window.innerHeight,
        flashUncovered: flash.contains(document.elementFromPoint(f.left + 12, f.top + f.height / 2)),
        targetInView: t.top >= under - 1 && t.top < window.innerHeight - 24,
        flashFocused: document.activeElement === flash,
        scrolled: window.scrollY,
      };
    }, target);
    const { scrolled, ...seen } = at;
    assert.deepEqual(seen, { flashVisible: true, flashUncovered: true, targetInView: true, flashFocused: true });
    assert.ok(scrolled > 200, `the page is at the edited item: ${scrolled}`);
    await page.keyboard.press('Tab');
    const next = await page.evaluate(() => {
      const r = document.activeElement.getBoundingClientRect();
      return { y: window.scrollY, seen: r.bottom > 0 && r.top < window.innerHeight };
    });
    assert.ok(Math.abs(next.y - scrolled) < 300 && next.seen, `Tab stays near: ${scrolled} -> ${next.y}`);
  };
  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
    const sized = page => page.setViewportSize(viewport);
    await check(`V2-1 Settings section save at ${viewport.width}`, '/admin/settings', async page => {
      await saveAndArrive(page, page.getByRole('button', { name: 'Save retention' }), '#audit');
    }, sized);
    await check(`V2-1 Users row save at ${viewport.width}`, '/admin/users', async page => {
      const id = await page.locator('button[aria-label^="Edit User"]').nth(18).getAttribute('data-toggle');
      await page.locator(`button[data-toggle="${id}"][aria-expanded]`).click();
      await saveAndArrive(page, page.locator(`#${id} button[aria-label^="Save User"]`), `#${id.replace('edit-', '')}`);
    }, sized);
    await check(`V2-1 Providers card save at ${viewport.width}`, '/admin/providers', async page => {
      await saveAndArrive(page, page.getByRole('button', { name: 'Save Provider mock', exact: true }), '#p-mock');
    }, sized);
  }

  await check('V2-1 a body swap shows the message at the #fragment', '/admin/users', async page => {
    await page.route('**/admin/stub-save', route => route.fulfill({
      contentType: 'text/html',
      body: '<main id="main" tabindex="-1"><div class="flash" role="status" tabindex="-1">Saved.</div><div style="height:2000px"></div><section class="panel" id="far"><h2>Far</h2></section><div style="height:2000px"></div></main>',
    }));
    await page.evaluate(() => history.replaceState(null, '', '#far'));
    await load(page, '<form method="post" action="/admin/stub-save"><button id="stub-save">Save</button></form>');
    await page.locator('#stub-save').click();
    await page.locator('#far > .flash').waitFor();
    await page.waitForTimeout(100);
    const top = await page.locator('.flash').evaluate(f => f.getBoundingClientRect().top);
    assert.ok(top >= 0 && top < 200, `flash top: ${top}`);
  });

  await check('V4-24 a new request removes the old success message', '/admin/users', async page => {
    await page.locator('#new-name').fill('flash-one');
    await Promise.all([page.waitForEvent('load'), page.getByRole('button', { name: 'Add user' }).click()]);
    await page.locator('.flash').waitFor();
    await page.locator('#new-name').fill('flash-one');
    await page.getByRole('button', { name: 'Add user' }).click();
    await page.locator('.form-error p').waitFor();
    assert.equal(await page.locator('.flash').count(), 0);
  });

  for (const path of ['/admin/guardrails', '/admin/hooks']) {
    await check(`GH-09 attach a key found by its prefix on ${path}`, path, async page => {
      const found = await page.request.get(`${base}/admin/search/keys?q=Bob`, { headers: { accept: 'application/json' } });
      const [key] = await found.json();
      const prefix = key.label.match(/\(([^)]+)\)/)[1];
      const form = page.locator('form[action$="/attach"]').first();
      const input = form.getByRole('combobox', { name: 'Virtual Key' });
      await input.pressSequentially(prefix);
      await page.waitForFunction(() => document.querySelectorAll('.cb-pop:not([hidden]) li[role=option]').length === 1);
      await listed(page).first().click();
      await leave(page);
      assert.equal(await input.evaluate(i => i.validationMessage), '');
      assert.equal(await form.locator('input[type=hidden][name=key_id]').inputValue(), String(key.id));
      await Promise.all([page.waitForEvent('load'), form.getByRole('button', { name: 'Add attachment' }).click()]);
      assert.match(await page.locator('.flash').innerText(), new RegExp(`attached to Virtual Key #${key.id}\\.`));
    });
  }

  await check('PICK-1 a server error marks the visible input of an id picker', '/admin/users', async page => {
    await load(page, `<form id="attach" method="post" action="/admin/x"><div class="field"><label for="vk">Virtual Key</label>
      <span class="cb" data-picker="single" data-strict data-kind="keys" data-id-value data-endpoint="/admin/search/keys">
      <select id="vk" name="key_id"><option value="">No Virtual Key</option><option value="7" selected>ci</option></select></span></div>
      <button>Add attachment</button><div class="form-error" role="alert" tabindex="-1"></div></form>`);
    await page.evaluate(() => {
      const slot = document.querySelector('#attach .form-error');
      slot.innerHTML = '<p data-field="key_id">This key is revoked.</p>';
      document.body.dispatchEvent(new CustomEvent('htmx:afterSettle', { bubbles: true, detail: { target: slot, xhr: { status: 400 } } }));
    });
    const input = page.locator('#vk');
    assert.equal(await input.getAttribute('aria-invalid'), 'true');
    assert.match(await input.getAttribute('aria-describedby'), /form-error-\d+/);
    assert.equal(await page.locator('#attach input[type=hidden][aria-invalid]').count(), 0);
    await input.press('End');
    await input.pressSequentially('x');
    assert.equal(await input.getAttribute('aria-invalid'), null);
    assert.equal(await page.locator('#attach .form-error').innerText(), '');
  });

  await check('RV1-8 "All MCP servers" ignores unmatched text in the hidden picker', '/admin/keys', async page => {
    const sent = [];
    await holdPosts(page, sent);
    await page.locator('button[aria-label^="Edit key"]').first().click();
    const row = page.locator('tr.edit-row:not([hidden])');
    const input = row.locator('input[id$="-mcp-allow"]');
    await input.fill('no-such/tool');
    await row.locator('input[name=mcp_all]').check();
    await row.getByRole('button', { name: 'Save MCP access' }).click();
    await page.waitForTimeout(200);
    assert.equal(sent.length, 1);
    await row.locator('input[name=mcp_all]').uncheck();
    assert.ok(await input.isEnabled(), 'usable again when the box is cleared');
  });

  await check('V1-6 the Live button shows its pressed state', '/admin/ledger', async page => {
    const live = page.locator('#ledger-live');
    const look = () => live.evaluate(b => [getComputedStyle(b).backgroundColor, getComputedStyle(b).borderColor].join());
    await page.mouse.move(0, 0);
    const off = await look();
    await live.press('Enter');
    assert.equal(await live.getAttribute('aria-pressed'), 'true');
    assert.notEqual(await look(), off);
    await live.press('Enter');
  });

  await check('V1-7 Usage has no invisible Tab stops on a phone', '/admin/usage', async page => {
    assert.equal(await page.locator('.usage thead a:visible').count(), 0);
    assert.ok(!(await page.locator('.sort-hint').isVisible()));
    await page.setViewportSize({ width: 1440, height: 900 });
    assert.ok(await page.locator('.usage thead a:visible').count() > 0);
  }, page => page.setViewportSize({ width: 390, height: 844 }));

  await check('V1-13 the header controls stay beside the brand', '/admin/users', async page => {
    const layout = () => page.evaluate(() => {
      const box = s => document.querySelector(s).getBoundingClientRect();
      const [brand, end, nav] = [box('.brand'), box('.bar-end'), box('header nav')];
      return {
        beside: end.top < brand.bottom && end.bottom > brand.top,
        overlap: nav.top < end.bottom - 1 && nav.bottom > end.top + 1 && nav.right > end.left,
        fits: end.right <= innerWidth && document.documentElement.scrollWidth <= innerWidth,
      };
    });
    const expected = { beside: true, overlap: false, fits: true };
    for (const mode of ['Full', 'Simple']) {
      await page.evaluate(mode => {
        document.querySelector('.account .trunc').textContent = 'account-' + 'x'.repeat(52);
        if (mode === 'Simple') { document.querySelector('.brand').insertAdjacentHTML('afterend', '<a class="tag info mode" href="/admin/settings">Simple Mode</a>'); }
      }, mode);
      for (const width of [721, 1085, 1100, 1280, 1366, 1440, 1560, 1920]) {
        await page.setViewportSize({ width, height: 800 });
        assert.deepEqual(await layout(), expected, `${mode} ${width}`);
      }
      await page.setViewportSize({ width: 390, height: 844 });
      assert.ok((await layout()).fits, `${mode} 390`);
    }
  });

  for (const width of [1440, 1100, 390]) {
    await check(`V6-19 an in-page link stops just below the header at ${width}`, '/admin/settings', async page => {
      await page.locator('.toc a[href="#observability-h"]').click();
      await page.waitForTimeout(100);
      const gap = await page.evaluate(() => {
        const header = document.querySelector('header');
        const under = getComputedStyle(header).position === 'sticky' ? header.offsetHeight : 0;
        return document.getElementById('observability-h').getBoundingClientRect().top - under;
      });
      assert.ok(gap >= 0 && gap < 24, `gap: ${gap}`);
    }, page => page.setViewportSize({ width, height: 800 }));
  }

  await check('V5-18 an error on a rule name keeps the columns', '/admin/guardrails', async page => {
    await page.locator('.guard-set [data-add-rule]').first().click();
    const places = await page.evaluate(() => {
      const grid = document.querySelector('.rule-list .rule-grid');
      const at = () => [...grid.querySelectorAll(':scope > :not(.form-error)')].map(x => {
        const r = x.getBoundingClientRect(), g = grid.getBoundingClientRect();
        return [r.left - g.left, r.top - g.top, r.width].map(Math.round).join();
      });
      const before = at();
      const slot = grid.closest('form').querySelector('.form-error');
      slot.innerHTML = `<p data-field="${grid.querySelector('input').name}">Enter a name.</p>`;
      document.body.dispatchEvent(new CustomEvent('htmx:afterSettle', { bubbles: true, detail: { target: slot, xhr: { status: 400 } } }));
      return { moved: slot.parentElement === grid, before, after: at() };
    });
    assert.ok(places.moved);
    assert.deepEqual(places.after, places.before);
  }, page => page.setViewportSize({ width: 1440, height: 900 }));

  await check('V4-11 the key expiry shows the whole date and time', '/admin/keys', async page => {
    assert.ok(await page.locator('input[name=expires_at]').first().evaluate(i => i.offsetWidth) >= 170);
  });

  await check('V4-23 a key card uses the row beside the label', '/admin/keys', async page => {
    const card = await page.evaluate(() => {
      const row = document.querySelector('table.keys tbody tr');
      row.cells[0].insertAdjacentHTML('beforeend', '<span class="sub">ci</span>');
      const text = cell => {
        cell.textContent = 'word '.repeat(60);
        const range = document.createRange();
        range.selectNodeContents(cell);
        return range.getBoundingClientRect().width;
      };
      return {
        room: row.clientWidth - 9.5 * 12,
        values: [...row.querySelectorAll('td[data-label]')].map(text),
        labelBelow: row.querySelector('.sub:last-child').getBoundingClientRect().top >= row.querySelector('button').getBoundingClientRect().bottom,
      };
    });
    assert.ok(card.values.every(width => width > card.room - 40 && width <= card.room), JSON.stringify(card));
    assert.ok(card.labelBelow, 'the label is below the title line');
  }, page => page.setViewportSize({ width: 390, height: 844 }));

  await check('V1-3 a value, its Copy button and a link are apart', '/admin/users', async page => {
    await load(page, '<dl class="kv"><div><dt>Entry</dt><dd id="group">#7 <button type="button" class="ghost">Copy</button> <a href="#x">Timeline</a></dd></div></dl>');
    const gaps = await page.evaluate(() => {
      const group = document.getElementById('group');
      const range = document.createRange();
      range.selectNode(group.firstChild);
      const [text, copy, link] = [range, ...group.children].map(x => x.getBoundingClientRect());
      return [copy.left - text.right, link.left - copy.right];
    });
    assert.ok(gaps.every(gap => gap >= 7 && gap <= 13), JSON.stringify(gaps));
  });

  // Unbroken 60-character names of each kind that a form accepts.
  await check('V2-4 long names do not widen a page on a phone', '/admin/users', async page => {
    const long = kind => `${kind}-`.padEnd(60, 'x');
    const saved = await page.evaluate(async forms => {
      const all = [];
      for (const [path, fields] of forms) {
        const response = await fetch(path, { method: 'POST', redirect: 'manual', body: new URLSearchParams(fields) });
        all.push(response.type);
      }
      return all;
    }, [
      ['/admin/teams', { name: long('team') }],
      ['/admin/users', { name: long('user'), team_name: long('team') }],
      ['/admin/providers', { name: long('provider'), kind: 'openai', base_url: 'http://127.0.0.1:9', api_key: 'sk-test-1234' }],
      ['/admin/models', { name: long('model'), provider: long('provider') }],
      ['/admin/guardrails', { name: long('set'), max_text_bytes: '1024', enabled: 'on', rules: '[]' }],
      ['/admin/settings/accounts', { username: long('account'), role: 'viewer', password: 'long-password-1' }],
    ]);
    assert.deepEqual(saved, Array(6).fill('opaqueredirect'));
    const wide = [];
    for (const path of [`users?q=${long('user')}`, `teams?q=${long('team')}`, `providers?q=${long('provider')}`, `models?q=${long('model')}`, 'keys', 'guardrails', 'hooks', 'settings']) {
      await page.goto(`${base}/admin/${path}`);
      const over = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
      if (over > 0) wide.push(`${path.slice(0, 12)} +${over}`);
    }
    assert.deepEqual(wide, []);
  }, page => page.setViewportSize({ width: 390, height: 844 }));

  await browser.close();
  assert.deepEqual(failures, []);
}

main().catch(error => {
  console.error(error.message);
  process.exit(1);
});
