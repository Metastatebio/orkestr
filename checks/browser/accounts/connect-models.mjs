// CI-only: the first page without models, then the real setup page files with
// synthetic replies. The setup service behind them is covered by the image CI.
import assert from 'node:assert/strict';
import {mkdir, readFile} from 'node:fs/promises';
import {join} from 'node:path';
import puppeteer from 'puppeteer';
import {startMock, A} from '../mocks/workspace-mock.mjs';

assert.equal(process.env.CI, 'true', 'Run only in isolated CI');
const {server, origin} = await startMock(process.env.UI_BUNDLE_DIR);
const types = {html:'text/html', css:'text/css', js:'text/javascript'};
const nginx = await readFile('packaging/oss/nginx-setup.conf', 'utf8');
const policy = /Content-Security-Policy "([^"]+)"/.exec(nginx)[1];
const providers = {codex:{signed_in:false, login:null}, claude:{signed_in:false}};
const posts = [];
let browser;
try {
    browser = await puppeteer.launch({headless:true, args:['--no-sandbox']});
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.setRequestInterception(true);
    page.on('request', async request => {
        const path = new URL(request.url()).pathname;
        const json = (status, value) => request.respond({status, contentType:'application/json', body:JSON.stringify(value)});
        if (path === '/api/v2/browser/session') return json(200, {csrf_token:'synthetic-csrf', global_conversation_id:A});
        if (path === '/api/v2/beta') return json(404, {code:'beta_unconfigured'});
        if (path.startsWith('/api/v2/oss-setup/')) {
            if (request.method() === 'POST') posts.push(path);
            return json(200, {configured:false, configuring:false, error:null, providers});
        }
        if (path.startsWith('/setup/')) {
            const file = path.slice('/setup/'.length) || 'index.html';
            return request.respond({status:200, contentType:types[file.split('.').pop()],
                headers:{'Content-Security-Policy':policy}, body:await readFile(join('packaging/oss/setup', file))});
        }
        return request.continue();
    });
    const sizes = [[1280, 800], [390, 844]];
    const look = async name => {
        const seen = [];
        for (const [width, height] of sizes) {
            await page.setViewport({width, height});
            assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `${name} scrolls sideways at ${width}`);
            if (process.env.SCREENSHOT_DIR) {
                await mkdir(process.env.SCREENSHOT_DIR, {recursive:true});
                await page.screenshot({path:join(process.env.SCREENSHOT_DIR, `${name}-${width}.png`), fullPage:true});
            }
            seen.push(await page.evaluate(() => {
                const card = document.querySelector('.first-step, #codex').getBoundingClientRect();
                const title = document.createRange();
                const name = document.querySelector('.app-brand') ?? document.querySelector('body > header');
                title.selectNodeContents(name);
                return {shown:name.offsetWidth > 20, left:Math.round(card.left), width:Math.round(card.width), title:Math.round(title.getBoundingClientRect().left)};
            }));
        }
        return seen;
    };
    await page.goto(origin, {waitUntil:'networkidle2'});
    await page.waitForSelector('#connect-models');
    const first = await look('first-page');
    for (const place of first) assert.ok(place.shown && place.title >= 8, `The name is hidden or touches the edge: ${JSON.stringify(place)}`);
    await page.click('#connect-models');
    await page.waitForSelector('#claude:not([hidden])');
    assert.deepEqual(await look('setup-page'), first, 'The setup page has the same width and title place as the first page');

    // Claude: a command to copy, and nothing on the page that could take a code.
    const claude = await page.$eval('#claude', element => ({text:element.textContent,
        controls:element.querySelectorAll('input, button, form, a').length}));
    assert.match(claude.text, /orkestr-beta login claude/);
    assert.equal(claude.controls, 0);
    providers.claude.signed_in = true;
    await page.waitForFunction(() => document.querySelector('#claude-state').textContent === 'signed in'
        && document.querySelector('#claude-start').hidden, {timeout:10000});
    await page.click('#codex-button');
    await page.waitForFunction(() => !document.querySelector('#codex-button').disabled);
    assert.deepEqual(posts, ['/api/v2/oss-setup/login/codex/start']);
    assert.deepEqual(errors, []);
    console.log('PASS: first page without models and the setup page; Claude is signed in only from a terminal');
} finally {
    if (browser) await browser.close();
    await new Promise(resolve => server.close(resolve));
}
