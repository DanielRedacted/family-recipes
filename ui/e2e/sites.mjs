// Site report: how each way of reading a web page does on a list of recipe addresses.
// node e2e/sites.mjs <admin-url> <file of addresses, one per line> [routes, default http,browser,archive]
//
// For each address and route it starts an import with `only` (the Mac may choose the route), waits,
// prints how the recipe was read, its ingredient and step counts and the time, then cancels the job:
// nothing is saved. One request at a time. `browser` needs the desktop app (`npm run app`); against
// recipes-server it reports that it isn't there. Keep the address file outside the repository.
import { chromium } from '@playwright/test';
import fs from 'node:fs';

const [url, list, routesArg] = process.argv.slice(2);
if (!url || !list) {
  console.error('usage: node e2e/sites.mjs <admin-url> <addresses.txt> [http,browser,archive]');
  process.exit(2);
}
const routes = (routesArg ?? 'http,browser,archive').split(',');
const addresses = fs.readFileSync(list, 'utf8').split('\n').map((l) => l.trim()).filter((l) => /^https?:\/\//.test(l));

const browser = await chromium.launch();
const page = await (await browser.newContext()).newPage();
await page.goto(url);
await page.waitForLoadState('networkidle');

/** One import, read from inside the signed-in app page (same origin, so the CSRF guard is met). */
const run = (address, only) => page.evaluate(async ({ address, only }) => {
  const call = async (method, path, body) => {
    const r = await fetch(path, { method, headers: { 'X-Recipes': '1', 'Content-Type': 'application/json' }, body: body && JSON.stringify(body) });
    const t = await r.text();
    if (!r.ok) throw new Error(t || r.status);
    return t ? JSON.parse(t) : null;
  };
  const t0 = performance.now();
  const { job } = await call('POST', '/api/import/url', { url: address, only });
  for (;;) {
    await new Promise((r) => setTimeout(r, 500));
    const s = await call('GET', `/api/import/${job}`);
    if (s.status === 'running') continue;
    await call('DELETE', `/api/import/${job}`);
    const secs = ((performance.now() - t0) / 1000).toFixed(1);
    if (s.status !== 'ready') return { result: s.status, detail: s.error ?? '', secs };
    const md = s.markdown;
    return {
      result: s.method,
      ingredients: (md.match(/^\s*- /gm) ?? []).length,
      steps: (md.match(/^\s*\d+\. /gm) ?? []).length,
      detail: s.via ? `${s.via.route}${s.via.date ? ` ${s.via.date}` : ''}` : '',
      secs,
    };
  }
}, { address, only });

const rows = [];
for (const address of addresses) {
  for (const only of routes) {
    let r;
    try { r = await run(address, only); } catch (e) { r = { result: 'error', detail: String(e.message ?? e), secs: '' }; }
    const row = { site: new URL(address).hostname.replace(/^www\./, ''), route: only, ...r };
    rows.push(row);
    console.log([row.site, row.route, row.result, row.ingredients ?? '', row.steps ?? '', `${row.secs}s`, row.detail].join('\t'));
  }
}

// a site passes when some live route gave the site's recipe data with ingredients and steps
const data = (r) => !['page', 'sections', 'failed', 'waiting', 'error'].includes(r.result) && r.ingredients > 0 && r.steps > 0;
const sites = [...new Set(rows.map((r) => r.site))];
const short = sites.filter((s) => !rows.some((r) => r.site === s && r.route !== 'archive' && data(r)));
console.log(`\n${sites.length - short.length} of ${sites.length} sites gave a usable recipe by a live route.`);
if (short.length) console.log(`Short of that: ${short.join(', ')}`);
await browser.close();
