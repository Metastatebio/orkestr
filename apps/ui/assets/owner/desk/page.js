// One desk for its signed-in owner. With a mouse this page hands over to the desk's own web client; on a phone it is
// the client: noVNC's protocol core from the desk, with touch, zoom and phone keyboard handled here.
const slug = location.pathname.split("/")[2];
const base = `/api/v2/desktops/${slug}`;
const $ = (id) => document.getElementById(id);
const touchScreen = matchMedia("(pointer: coarse)").matches;
const RENEW_MS = 10 * 60_000, LONG_PRESS_MS = 500, SLOP = 8, ZOOM_MAX = 3;
let csrf = "", rfb = null, keysym = null, keysyms = null, retries = 0;
// noVNC drops every key until the desk answered.
let ready = false;

$("desk").textContent = slug;
document.title = `Desk ${slug}`;

async function api(path, body) {
  const response = await fetch(path, body === undefined ? { cache: "no-store" } : {
    method: "POST", headers: { "content-type": "application/json", "x-orkestr-csrf": csrf }, body: JSON.stringify(body),
  });
  // The sign-in in front of Orkestr ended: it answers in plain text, and loading the page again leads through it.
  if (response.status === 401 && !response.headers.get("content-type")?.includes("json")) {
    location.reload();
    return new Promise(() => {});
  }
  return { ok: response.ok, status: response.status, value: await response.json().catch(() => ({})) };
}

// What stands in the way of the desk: `show` is the one control that helps.
function notice(message, show = "retry", error = "") {
  $("notice").hidden = false;
  $("controls").hidden = true;
  $("status").textContent = "";
  $("message").textContent = message;
  $("error").textContent = error;
  for (const id of ["start", "retry", "signin"]) $(id).hidden = id !== show;
}

async function open() {
  try {
    const session = await api("/api/v2/browser/session");
    if (session.status === 401) return notice(`Sign in to open the desk ${slug}.`, "signin");
    csrf = session.value.csrf_token;
    // Records that the owner is on this desk, so other chats leave it alone.
    const link = await api(`${base}/link`, {});
    if (link.status === 404) return notice(`There is no desk called ${slug}.`, "");
    if (!session.ok || !link.ok) return notice("Orkestr cannot reach its desks right now.");
    const client = await fetch(`${base}/view/core/rfb.js`);
    if (client.status === 502) return notice("This desk is stopped.", "start");
    if (!client.ok) return notice("This desk does not show its screen right now.");
    if (!touchScreen) {
      return location.replace(`${base}/view/vnc.html?path=api/v2/desktops/${slug}/view/websockify&autoconnect=true&resize=remote`);
    }
    await connect();
  } catch {
    notice("No connection to Orkestr.");
  }
}

$("signin").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = new FormData(event.target);
  const signed = await api("/api/v2/browser/session", {
    username: form.get("username"), password: form.get("password"), remember: form.has("remember"),
  }).catch(() => null);
  if (!signed?.ok) {
    $("error").textContent = signed && signed.status < 500 && signed.status !== 429 ? "Username or password is not right." : "Sign-in is not possible right now. Try again in a minute.";
    return;
  }
  event.target.reset();
  location.reload();
});
$("retry").addEventListener("click", () => { retries = 0; open(); });
$("start").addEventListener("click", async () => {
  $("start").disabled = true;
  $("message").textContent = "Starting the desk…";
  const started = await api(`${base}/start`, {}).catch(() => null);
  $("start").disabled = false;
  // Already running: its screen is still coming up.
  if (!started?.ok && started?.status !== 409) return notice("This desk is stopped.", "start", "It did not start. Try again.");
  setTimeout(open, 2000);
});

// ---- the connection ---------------------------------------------------------------------------

async function connect() {
  const [{ default: RFB }, names, lookup] = await Promise.all([
    import(`${base}/view/core/rfb.js`), import(`${base}/view/core/input/keysym.js`), import(`${base}/view/core/input/keysymdef.js`)]);
  keysym = names.default;
  keysyms = lookup.default;
  $("notice").hidden = true;
  $("controls").hidden = false;
  $("status").textContent = "Connecting…";
  const old = rfb;
  rfb = null;
  ready = false;
  old?.disconnect();
  $("screen").replaceChildren();
  const scheme = location.protocol === "https:" ? "wss" : "ws";
  const current = new RFB($("screen"), `${scheme}://${location.host}${base}/view/websockify`, { shared: true });
  rfb = current;
  rfb.scaleViewport = true;
  rfb.focusOnClick = false;
  rfb.background = "#101714";
  rfb.addEventListener("connect", () => { if (rfb !== current) return; ready = true; retries = 0; $("status").textContent = ""; layout(); replay(); });
  rfb.addEventListener("clipboard", (event) => {
    $("copied-text").value = event.detail.text;
  });
  rfb.addEventListener("disconnect", () => {
    if (rfb !== current) return;
    rfb = null;
    ready = false;
    if (document.hidden) return; // reconnected when the page is seen again
    if (++retries > 4) return notice("The connection to this desk ended.");
    $("status").textContent = "Reconnecting…";
    setTimeout(() => { if (!rfb) open(); }, 1000 * retries);
  });
}

document.addEventListener("visibilitychange", () => {
  if (!document.hidden && !rfb && !$("controls").hidden) open();
});
setInterval(() => { if (rfb && !document.hidden) api(`${base}/link`, {}).catch(() => {}); }, RENEW_MS);

// ---- zoom and position ------------------------------------------------------------------------

// zoom 1 shows the whole desk. The desk is drawn at its shown size, so text stays sharp and noVNC maps every point.
let zoom = 1, left = 0, top_ = 0;
const canvas = () => $("screen").querySelector("canvas");
const clamp = (value, low, high) => Math.min(high, Math.max(low, value));

function size() {
  const view = $("view"), desk = canvas();
  if (!desk?.width) return null;
  const fit = Math.min(view.clientWidth / desk.width, view.clientHeight / desk.height);
  return { view, fit, width: desk.width * fit * zoom, height: desk.height * fit * zoom, fill: view.clientHeight / (desk.height * fit) };
}

function layout() {
  const s = size();
  if (!s) return;
  const place = (value, room, length) => (length <= room ? (room - length) / 2 : clamp(value, room - length, 0));
  left = place(left, s.view.clientWidth, s.width);
  top_ = place(top_, s.view.clientHeight, s.height);
  Object.assign($("screen").style, { width: `${s.width}px`, height: `${s.height}px`, transform: `translate(${left}px, ${top_}px)` });
  $("zoom").textContent = zoom > 1.01 ? "Whole desk" : "Zoom in";
}

// Moves the view and returns what was left over because an edge was reached.
function pan(dx, dy) {
  const before = [left, top_];
  left += dx;
  top_ += dy;
  layout();
  return [dx - (left - before[0]), dy - (top_ - before[1])];
}

function zoomTo(next, x, y) {
  const s = size();
  if (!s) return;
  next = clamp(next, 1, Math.max(ZOOM_MAX, s.fill, 1.5 / s.fit));
  const ratio = next / zoom;
  left = x - (x - left) * ratio;
  top_ = y - (y - top_) * ratio;
  zoom = next;
  layout();
}

$("zoom").addEventListener("click", () => {
  const s = size();
  if (!s) return;
  const at = lastTap || { x: 0, y: 0 };
  zoomTo(zoom > 1.01 ? 1 : Math.max(s.fill, 2), at.x, at.y);
});

// The page is as high as what the phone keyboard leaves free.
let room = 0;
function resize() {
  const seen = window.visualViewport;
  const width = $("view").clientWidth, shrunk = seen.height < room;
  room = seen.height;
  $("app").style.height = `${seen.height}px`;
  $("app").style.transform = `translateY(${seen.offsetTop}px)`;
  document.body.classList.toggle("typing", innerHeight - seen.height > 120);
  const s = size();
  if (!s) return;
  // The desk keeps its size when the keyboard opens: the zoom is relative to the free room.
  if (shownFit && width === shownWidth) zoom = Math.max(1, zoom * shownFit / s.fit);
  shownFit = s.fit;
  shownWidth = width;
  layout();
  if (shrunk && lastTap && lastTap.y > $("view").clientHeight - 60) { const by = $("view").clientHeight / 2 - lastTap.y; pan(0, by); lastTap.y += by; }
}
let shownFit = 0, shownWidth = 0;
window.visualViewport.addEventListener("resize", resize);
window.visualViewport.addEventListener("scroll", resize);
new ResizeObserver(resize).observe($("view"));

// ---- touch ------------------------------------------------------------------------------------
// Tap: click. Move: move the zoomed view, then scroll the desk. Hold: right click, or drag when moved.
// Two fingers: zoom.

let gesture = null, lastTap = null;

function mouse(type, at, button = 0) {
  const box = $("view").getBoundingClientRect();
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, button, clientX: box.left + at.x, clientY: box.top + at.y });
  // After a press noVNC follows the pointer on the window until the release.
  (type === "mousedown" || !document.captureElement ? canvas() : window)?.dispatchEvent(event);
}
function click(at, button = 0) {
  mouse("mousemove", at);
  mouse("mousedown", at, button);
  mouse("mouseup", at, button);
}
function wheel(at, dx, dy) {
  const box = $("view").getBoundingClientRect(), s = size();
  if (!s) return;
  const scale = s.fit * zoom;
  canvas().dispatchEvent(new WheelEvent("wheel", { bubbles: true, cancelable: true, clientX: box.left + at.x, clientY: box.top + at.y, deltaX: -dx / scale, deltaY: -dy / scale }));
}
function points(event) {
  const box = $("view").getBoundingClientRect();
  return [...event.touches].map((t) => ({ x: t.clientX - box.left, y: t.clientY - box.top }));
}
const middle = ([a, b]) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });
const apart = ([a, b]) => Math.hypot(a.x - b.x, a.y - b.y) || 1;

const area = $("touch");
area.addEventListener("touchstart", (event) => {
  event.preventDefault();
  const at = points(event);
  if (gesture) clearTimeout(gesture.timer);
  if (gesture?.kind === "drag") mouse("mouseup", gesture.at);
  if (at.length > 1) { gesture = { kind: "zoom", at: middle(at), apart: apart(at) }; return; }
  gesture = { kind: "tap", start: at[0], at: at[0] };
  gesture.timer = setTimeout(() => { if (gesture?.kind === "tap") { gesture.kind = "hold"; $("status").textContent = "Drag, or let go for a right click"; } }, LONG_PRESS_MS);
}, { passive: false });
area.addEventListener("touchmove", (event) => {
  event.preventDefault();
  const at = points(event);
  if (!gesture) return;
  if (gesture.kind === "zoom") {
    if (at.length < 2) return;
    const center = middle(at), distance = apart(at);
    zoomTo(zoom * distance / gesture.apart, center.x, center.y);
    pan(center.x - gesture.at.x, center.y - gesture.at.y);
    gesture.at = center;
    gesture.apart = distance;
    return;
  }
  if (["tap", "hold"].includes(gesture.kind)) {
    if (Math.hypot(at[0].x - gesture.start.x, at[0].y - gesture.start.y) < SLOP) return;
    clearTimeout(gesture.timer);
    if (gesture.kind === "hold") { mouse("mousemove", gesture.start); mouse("mousedown", gesture.start); gesture.kind = "drag"; } else gesture.kind = "move";
  }
  if (gesture.kind === "drag") mouse("mousemove", at[0]);
  else {
    const rest = pan(at[0].x - gesture.at.x, at[0].y - gesture.at.y);
    if (Math.abs(rest[0]) > .5 || Math.abs(rest[1]) > .5) wheel(gesture.start, rest[0], rest[1]);
  }
  gesture.at = at[0];
}, { passive: false });
function finish(event) {
  event.preventDefault();
  if (!gesture || event.touches.length) return;
  clearTimeout(gesture.timer);
  if (gesture.kind === "drag") mouse("mouseup", gesture.at);
  else if (event.type === "touchend" && ["tap", "hold"].includes(gesture.kind)) {
    lastTap = gesture.start;
    click(gesture.start, gesture.kind === "hold" ? 2 : 0);
  }
  if (["hold", "drag"].includes(gesture.kind)) $("status").textContent = "";
  gesture = null;
}
area.addEventListener("touchend", finish, { passive: false });
area.addEventListener("touchcancel", finish, { passive: false });

// ---- keyboard and clipboard -------------------------------------------------------------------

const press = (name) => ready && rfb.sendKey(keysym[`XK_${name}`]);
const type = (text) => { for (const char of text) char === "\n" ? press("Return") : ready && rfb.sendKey(keysyms.lookup(char.codePointAt(0))); };

// Phone keyboards send no key codes: the hidden field keeps filler to delete from, and every change is replayed as
// backspaces and text. That covers corrections and accents too. What is typed while the desk reconnects follows then.
const live = $("live"), FILLER = "\u00a0".repeat(50);
let typed = FILLER;
const reset = () => { live.value = typed = FILLER; live.setSelectionRange(FILLER.length, FILLER.length); };
// One Backspace deletes one character as people see it, such as a whole emoji.
const characters = (text) => [...new Intl.Segmenter().segment(text)].map((part) => part.segment);
function replay() {
  if (!ready || !live.value) return;
  const now = characters(live.value), before = characters(typed);
  let same = 0;
  while (same < before.length && before[same] === now[same]) same++;
  for (let i = same; i < before.length; i++) press("BackSpace");
  type(now.slice(same).join(""));
  typed = live.value;
}
live.addEventListener("input", (event) => {
  replay();
  const now = live.value;
  if (ready && !event.isComposing && (now.length < 10 || now.length > 200 || now.endsWith("\n"))) reset();
});
live.addEventListener("focus", () => { if (ready || !live.value) reset(); $("keyboard").setAttribute("aria-pressed", "true"); });
live.addEventListener("blur", () => $("keyboard").setAttribute("aria-pressed", "false"));
$("keyboard").addEventListener("click", () => (document.activeElement === live ? live.blur() : live.focus()));
// A tap on a key does not close the phone keyboard.
$("controls").addEventListener("pointerdown", (event) => { if (event.target.matches(".keys button")) event.preventDefault(); });
const waiting = () => { $("status").textContent = "Not connected yet, nothing was sent. Try again in a moment."; };
$("controls").addEventListener("click", (event) => {
  const { key, ctrl } = event.target.dataset;
  if ((key || ctrl) && !ready) return waiting();
  if (key) press(key);
  if (!ctrl) return;
  // The desk sends what is selected there, after a moment, into the field this shows.
  if (ctrl === "c") $("copied").hidden = false;
  rfb.sendKey(keysym.XK_Control_L, "ControlLeft", true);
  type(ctrl);
  rfb.sendKey(keysym.XK_Control_L, "ControlLeft", false);
});
$("send").addEventListener("submit", (event) => {
  event.preventDefault();
  if (!ready) return waiting(); // the text stays in the field
  type($("text").value);
  $("text").value = "";
});
$("copied").addEventListener("submit", async (event) => {
  event.preventDefault();
  $("copied-text").select();
  await navigator.clipboard.writeText($("copied-text").value).then(() => { $("copied").hidden = true; }, () => {});
});
$("copied-close").addEventListener("click", () => { $("copied").hidden = true; });

resize();
open();
