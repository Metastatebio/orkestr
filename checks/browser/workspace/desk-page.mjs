// The desk page (/desk/<slug>) on a phone, against a synthetic API and a stand-in for the desk's noVNC core that
// records what the page sends. Sign-in, start, tap, pan, scroll, pinch, hold, typing, copy; and the hand-over with a mouse.
import assert from 'node:assert/strict';
import {readFile, mkdir} from 'node:fs/promises';
import {createServer} from 'node:http';
import puppeteer from 'puppeteer';

assert.equal(process.env.CI, 'true', 'Run only against the isolated synthetic API');
const file = name => readFile(new URL(`../../../apps/ui/assets/owner/desk/${name}`, import.meta.url));
const VIEW = '/api/v2/desktops/sample/view/';
const CLIENT = {
    'core/rfb.js': `export default class RFB extends EventTarget {
        constructor(target, url, options) {
            super(); window.sent = []; window.rfb = this; this.url = url; this.options = options;
            const canvas = Object.assign(document.createElement('canvas'), {width: 1000, height: 600});
            canvas.style.cssText = 'display:block;width:100%;height:100%'; target.append(canvas);
            const at = e => { const r = canvas.getBoundingClientRect(); return [(e.clientX - r.left) / r.width * 1000, (e.clientY - r.top) / r.height * 600].map(Math.round); };
            for (const type of ['mousedown', 'mousemove', 'mouseup']) canvas.addEventListener(type, e => window.sent.push([type, e.button, ...at(e)]));
            canvas.addEventListener('wheel', e => window.sent.push(['wheel', Math.sign(e.deltaX), Math.sign(e.deltaY)]));
            if (!window.slow) setTimeout(() => this.answer());
        }
        answer() { this.answered = true; this.dispatchEvent(new Event('connect')); }
        sendKey(...key) { if (this.answered) window.sent.push(['key', ...key.filter(k => k !== undefined)]); }
        disconnect() {}
    }`,
    'core/input/keysym.js': 'export default {XK_Return: "Return", XK_Tab: "Tab", XK_BackSpace: "BackSpace", XK_Escape: "Escape", XK_Control_L: "Control"};',
    'core/input/keysymdef.js': 'export default {lookup: code => String.fromCodePoint(code)};',
};
const state = {signedIn: false, running: false, links: 0, logins: []};
const server = createServer(async (request, response) => {
    const {pathname} = new URL(request.url, 'http://synthetic');
    const send = (status, type, body) => { response.writeHead(status, {'content-type': type}); response.end(body); };
    const json = (status, value = {}) => send(status, 'application/json', JSON.stringify(value));
    let body = '';
    for await (const part of request) body += part;
    if (request.method === 'POST' && !pathname.endsWith('/session')) assert.equal(request.headers['x-orkestr-csrf'], 'synthetic-csrf');
    if (pathname === '/desk/page.js') return send(200, 'text/javascript', await file('page.js'));
    if (pathname === '/desk/sample') return send(200, 'text/html; charset=utf-8', await file('page.html'));
    if (pathname === '/api/v2/browser/session') {
        if (request.method === 'POST') { state.logins.push(JSON.parse(body)); state.signedIn = JSON.parse(body).password === 'right'; }
        return state.signedIn ? json(200, {csrf_token: 'synthetic-csrf'}) : json(401);
    }
    if (pathname === '/api/v2/desktops/sample/link') { state.links++; return json(200); }
    if (pathname === '/api/v2/desktops/sample/start') { state.running = true; return json(200); }
    if (pathname === `${VIEW}vnc.html`) return send(200, 'text/html', 'desk client');
    const module = pathname.startsWith(VIEW) && CLIENT[pathname.slice(VIEW.length)];
    if (module) return state.running ? send(200, 'text/javascript', module) : json(502);
    return json(404);
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const address = `http://127.0.0.1:${server.address().port}/desk/sample`;
const browser = await puppeteer.launch({headless: true, args: ['--no-sandbox']});
try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.emulate({userAgent: await browser.userAgent(), viewport: {width: 390, height: 750, deviceScaleFactor: 2, isMobile: true, hasTouch: true}});
    const shot = async name => { if (process.env.SCREENSHOT_DIR) { await mkdir(process.env.SCREENSHOT_DIR, {recursive: true}); await page.screenshot({path: `${process.env.SCREENSHOT_DIR}/desk-page-${name}.png`}); } };
    const visible = id => page.waitForSelector(`#${id}`, {visible: true, timeout: 10_000});
    const sent = () => page.evaluate(() => window.sent.splice(0));
    const cdp = await page.createCDPSession();
    const touch = (type, ...points) => cdp.send('Input.dispatchTouchEvent', {type, touchPoints: points.map(([x, y], id) => ({x, y, id}))});
    const drag = async (from, to) => {
        await touch('touchStart', from);
        for (let i = 1; i <= 5; i++) await touch('touchMove', from.map((v, k) => v + (to[k] - v) * i / 5));
        await touch('touchEnd');
    };
    const desk = () => page.$eval('#screen', el => { const r = el.getBoundingClientRect(); return {left: r.left, top: r.top, width: r.width, height: r.height}; });

    // Sign in, and come back to this desk.
    await page.goto(address);
    await visible('signin');
    await shot('sign-in');
    for (const password of ['wrong', 'right']) {
        await page.$eval('[name=password]', el => { el.value = ''; });
        await page.$eval('[name=username]', el => { el.value = ''; });
        await page.type('[name=username]', 'owner');
        await page.type('[name=password]', password);
        await page.tap('#signin button');
        if (password === 'wrong') await page.waitForFunction(() => document.getElementById('error').textContent.includes('not right'));
    }
    await visible('start');
    assert.equal(page.url(), address);
    assert.deepEqual(state.logins.at(-1), {username: 'owner', password: 'right', remember: true});
    assert.ok(state.links >= 1, 'the owner viewing window is recorded');

    // A stopped desk starts from here.
    await page.tap('#start');
    await visible('controls');
    await page.waitForFunction(() => document.getElementById('status').textContent === '');
    assert.equal(await page.evaluate(() => window.rfb.url), address.replace('http', 'ws').replace('/desk/sample', `${VIEW}websockify`));
    let box = await desk();
    assert.ok(Math.abs(box.width - 390) < 1, 'the whole desk is shown first');

    // Tap clicks the point under the finger, also when zoomed.
    const click = (x, y) => [['mousemove', 0, x, y], ['mousedown', 0, x, y], ['mouseup', 0, x, y]];
    const near = (actual, expected) => {
        assert.equal(actual.length, expected.length, JSON.stringify(actual));
        actual.forEach((event, i) => event.forEach((v, k) => (typeof v === 'number' && k > 1 ? assert.ok(Math.abs(v - expected[i][k]) <= 2, JSON.stringify(actual)) : assert.equal(v, expected[i][k]))));
    };
    await page.touchscreen.tap(box.left + box.width / 2, box.top + box.height / 2);
    near(await sent(), click(500, 300));
    await page.tap('#zoom');
    box = await desk();
    assert.ok(box.width > 780, 'zoom shows at least twice the size');
    await page.touchscreen.tap(100, 300);
    near(await sent(), click(Math.round((100 - box.left) / box.width * 1000), Math.round((300 - box.top) / box.height * 600)));
    await shot('zoomed');

    // One finger moves the zoomed view; at its edge it scrolls the desk.
    await drag([200, 300], [150, 300]);
    assert.ok(Math.abs((await desk()).left - (box.left - 50)) < 2);
    assert.deepEqual(await sent(), []);
    await drag([200, 500], [200, 100]);
    await drag([200, 500], [200, 100]);
    assert.ok((await sent()).some(([type, , y]) => type === 'wheel' && y === 1), 'scrolls down');

    // Hold: right click, or a drag with the button down.
    await touch('touchStart', [200, 300]);
    await page.waitForFunction(() => document.getElementById('status').textContent.startsWith('Drag'));
    await touch('touchEnd');
    assert.deepEqual((await sent()).map(([type, button]) => [type, button]), [['mousemove', 0], ['mousedown', 2], ['mouseup', 2]]);
    await touch('touchStart', [200, 300]);
    await page.waitForFunction(() => document.getElementById('status').textContent.startsWith('Drag'));
    await touch('touchMove', [260, 300]);
    await touch('touchEnd');
    assert.deepEqual((await sent()).map(([type]) => type), ['mousemove', 'mousedown', 'mousemove', 'mouseup']);

    // Two fingers zoom back to the whole desk.
    await touch('touchStart', [50, 300], [350, 300]);
    await touch('touchMove', [190, 300], [210, 300]);
    await touch('touchEnd');
    assert.ok(Math.abs((await desk()).width - 390) < 1);
    assert.deepEqual(await sent(), []);

    // Typing with the phone keyboard, sending a text, keys, and copying from the desk.
    const keys = async () => (await sent()).filter(([type]) => type === 'key').map(([, ...key]) => key.join(':'));
    await page.tap('#keyboard');
    await page.keyboard.type('aé');
    await page.keyboard.press('Backspace');
    assert.deepEqual(await keys(), ['a', 'é', 'BackSpace']);
    // One Backspace takes a whole emoji, also one made of several code points.
    await page.keyboard.type('👍👩‍💻');
    await keys();
    await page.evaluate(() => { const live = document.getElementById('live'); live.value = live.value.slice(0, -'👩‍💻'.length); live.dispatchEvent(new InputEvent('input')); });
    await page.evaluate(() => { const live = document.getElementById('live'); live.value = live.value.slice(0, -'👍'.length); live.dispatchEvent(new InputEvent('input')); });
    assert.deepEqual(await keys(), ['BackSpace', 'BackSpace']);
    assert.equal(await page.evaluate(() => document.getElementById('live').value.trim()), 'a');

    // While the desk reconnects nothing is lost: a pasted text stays until it is sent, typing follows.
    await page.evaluate(() => { window.slow = true; window.old = window.rfb; window.old.dispatchEvent(new Event('disconnect')); });
    await page.type('#text', 'long text');
    await page.tap('#send button');
    await page.waitForFunction(() => window.rfb !== window.old);
    await page.tap('#send button');
    assert.equal(await page.$eval('#text', el => el.value), 'long text');
    assert.match(await page.$eval('#status', el => el.textContent), /nothing was sent/);
    await page.tap('#keyboard');
    await page.keyboard.type('xy');
    assert.deepEqual(await keys(), []);
    await page.evaluate(() => { window.slow = false; window.rfb.answer(); });
    assert.deepEqual(await keys(), ['x', 'y']);
    await page.tap('#send button');
    assert.equal((await keys()).join(''), 'long text');
    assert.equal(await page.$eval('#text', el => el.value), '');
    await page.type('#text', '4829');
    await page.tap('#send button');
    assert.deepEqual(await keys(), ['4', '8', '2', '9']);
    assert.equal(await page.$eval('#text', el => el.value), '');
    await page.tap('[data-key=Return]');
    await page.tap('[data-ctrl=c]');
    assert.deepEqual(await keys(), ['Return', 'Control:ControlLeft:true', 'c', 'Control:ControlLeft:false']);
    await visible('copied');
    await page.evaluate(() => window.rfb.dispatchEvent(new CustomEvent('clipboard', {detail: {text: 'code 77'}})));
    assert.equal(await page.$eval('#copied-text', el => el.value), 'code 77');
    await shot('copy');
    assert.deepEqual(errors, []);

    // With a mouse the desk's own client opens.
    const mouse = await browser.newPage();
    await mouse.goto(address);
    await mouse.waitForFunction(path => location.pathname === path, {}, `${VIEW}vnc.html`);
    console.log('Desk page: phone and mouse passed');
} finally {
    await browser.close();
    server.close();
}
