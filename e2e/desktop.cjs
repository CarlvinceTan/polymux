// The flows' `cua` API over the app's own DEBUG E2E channel: a unix socket in the instance's data dir.
// No outside driver and no Accessibility grant; nothing here can reach another app.
// Each part runs in its own process. A flow can only address its runner's pid.
// Usage: node desktop.cjs SOCKET PID APP BUNDLE < script
const net = require("node:net");
const { readFileSync } = require("node:fs");
const { setTimeout: sleep } = require("node:timers/promises");
const [socketPath, pidText, appName, bundle] = process.argv.slice(2);
const pid = Number(pidText);
const roles = Object.fromEntries([
  "Button", "CheckBox", "DisclosureTriangle", "Heading", "Image", "Link", "Menu", "MenuButton",
  "MenuItem", "Outline", "PopUpButton", "RadioButton", "ScrollArea", "Slider", "StaticText",
  "TextArea", "TextField", "Window",
].map(role => [role.toLowerCase(), `AX${role}`]));
// macOS normalizes AXCheckBox switches and AXPopUpButton controls.
roles.switch = roles.checkbox;
roles.combobox = roles.popupbutton;
roles.disclosure = roles.disclosuretriangle;
const windowButtons = { AXCloseButton: "Close", AXMinimizeButton: "Minimize", AXFullScreenButton: "Full Screen",
  AXZoomButton: "Zoom" };
const parents = new WeakMap();
// What the run did through a hook rather than as a person would; the runner reports it.
const stats = { calls: 0, hooks: {} };
const hooked = name => { stats.hooks[name] = (stats.hooks[name] ?? 0) + 1; };

// One connection; replies come back in request order. A relaunched app gets a new socket at the same path.
let socket, buffer = "", waiting = [];
function connect(deadline = Date.now() + 15000) {
  return new Promise((resolve, reject) => {
    const attempt = () => {
      const next = net.createConnection(socketPath);
      next.once("connect", () => {
        socket = next;
        next.on("data", chunk => {
          buffer += chunk;
          for (let i; (i = buffer.indexOf("\n")) >= 0;) {
            const line = buffer.slice(0, i);
            buffer = buffer.slice(i + 1);
            waiting.shift()?.resolve(JSON.parse(line));
          }
        });
        next.on("close", () => {
          if (socket === next) socket = null;
          for (const waiter of waiting.splice(0)) waiter.reject(new Error("The app closed the E2E channel"));
        });
        resolve();
      });
      next.once("error", error => {
        if (Date.now() > deadline) reject(new Error(`No E2E channel at ${socketPath}: ${error.code}`));
        else setTimeout(attempt, 100);
      });
    };
    attempt();
  });
}

async function call(cmd, args = {}) {
  if (!socket) { buffer = ""; await connect(); }
  stats.calls++;
  const reply = await new Promise((resolve, reject) => {
    waiting.push({ resolve, reject });
    socket.write(JSON.stringify({ cmd, ...args }) + "\n");
  });
  // The tripwire: anything that made the app active fails the flow on the spot.
  if (reply.activated) throw new Error(`The app became active during ${cmd} (pid ${pid})`);
  if (reply.error) throw new Error(`${cmd}: ${reply.error}`);
  return reply;
}

// In a fixed key order, so flows can compare frames as JSON.
const round = frame => frame && Object.fromEntries(["x", "y", "w", "h"].map(k => [k, Math.round(frame[k] * 100) / 100]));
const hidden = item => item.label.startsWith("Test scroll") || item.label.startsWith("Test menu: ");
const inside = (a, b) => a.x >= b.x - 1 && a.y >= b.y - 1 && a.x + a.w <= b.x + b.w + 1 && a.y + a.h <= b.y + b.h + 1;
const overlap = (a, b) => Math.min(a.x + a.w, b.x + b.w) > Math.max(a.x, b.x) && Math.min(a.y + a.h, b.y + b.h) > Math.max(a.y, b.y);
const clip = (a, b) => {
  const x = Math.max(a.x, b.x), y = Math.max(a.y, b.y);
  return { x, y, w: Math.max(0, Math.min(a.x + a.w, b.x + b.w) - x), h: Math.max(0, Math.min(a.y + a.h, b.y + b.h) - y) };
};

// One read of the whole app: AX elements, then the web views' controls, then the tracking menu.
async function snapshot() {
  const state = await call("snapshot");
  for (const w of state.windows) w.frame = round(w.frame);
  const windows = new Map(state.windows.map(w => [w.number, w]));
  const elements = [];
  const byIndex = [];
  // A text field in a scroll area with its own scroll bar is a multiline editor.
  const scrolling = new Set(state.elements.filter(e => e.role === "AXScrollBar" && e.parent != null).map(e => e.parent));
  for (const e of state.elements) {
    // AX frames carry float noise in the sixth decimal; flows compare them exactly.
    e.frame = round(e.frame);
    const parent = e.parent != null ? byIndex[e.parent] : null;
    const multiline = e.role === "AXTextArea" || (e.role === "AXTextField" && parent?.role === "AXScrollArea" &&
      scrolling.has(e.parent));
    const disclosure = e.role === "AXDisclosureTriangle";
    const owner = windows.get(e.window);
    // Visible area: the window, narrowed by each enclosing scroll area.
    let area = owner?.frame ?? { x: -1e6, y: -1e6, w: 2e6, h: 2e6 };
    if (parent?.area) area = parent.area;
    const item = {
      role: multiline ? roles.textarea : e.role,
      // Named as outside AX clients name it: by its title element, title, description, then placeholder;
      // a window's own buttons by what they do.
      label: windowButtons[e.subrole] || e.titled || e.title || e.label ||
        (e.role === "AXStaticText" ? e.value ?? "" : e.placeholder ?? ""),
      value: disclosure ? (String(e.value) === "1" ? "1" : "0") : e.value ?? (e.role === "AXTextField" ? "" : undefined),
      frame: e.frame, selected: e.selected, focused: e.focused, enabled: e.enabled, element_token: e.token,
      actions: e.actions, display_only: false, window_id: e.window, help: e.help, title: e.title, subrole: e.subrole,
      document: owner ? owner.document : false, area,
    };
    // Scroll areas carry the "Scroll" action and their descendants a scroller, as outside drivers report them.
    item.scroller = parent?.role === "AXScrollArea" ? parent.element_token : parent?.scroller;
    if (e.role === "AXScrollArea") item.actions = [...item.actions, "Scroll"];
    if (e.role === "AXScrollArea" && e.frame.w > 0) item.area = clip(area, e.frame);
    item.offscreen = e.frame.w > 0 && e.frame.h > 0 && !overlap(e.frame, area);
    byIndex.push(item);
    if (parent) parents.set(item, parent);
    if (e.depth === 1 && owner) owner.title = e.label || owner.title;
    elements.push(item);
  }
  for (const e of state.web ?? []) {
    e.frame = round(e.frame);
    const area = clip(windows.get(e.window)?.frame ?? e.clip, e.clip);
    elements.push({
      role: e.role, label: e.label, value: e.value, frame: e.frame, selected: false, focused: e.focused,
      enabled: e.enabled, element_token: e.token, actions: ["AXPress"], display_only: false, window_id: e.window,
      document: windows.get(e.window)?.document ?? true, area, offscreen: !overlap(e.frame, area), web: true,
    });
  }
  // A tracking menu whose rows the AX walk did not reach is listed from the menu itself.
  if (state.menu && !elements.some(e => e.role === roles.menuitem)) {
    for (const row of state.menu) {
      if (row.hidden || row.separator) continue;
      elements.push({ role: roles.menuitem, label: row.title, enabled: row.enabled, selected: row.state === 1,
        focused: false, element_token: `menu:${row.index}` + (row.sub != null ? `.${row.sub}` : ""), actions: ["AXPress"],
        frame: null, document: false,
        offscreen: false, display_only: false, menu: true });
    }
  }
  // Open and save panels draw out of process; their Cancel button is answered by the channel.
  if (state.panel) {
    elements.push({ role: roles.button, label: "Cancel", enabled: true, selected: false, focused: false,
      element_token: "panel:cancel", actions: ["AXPress"], frame: state.panel.frame, document: false, offscreen: false,
      display_only: false, window_id: state.panel.window, panel: true });
  }
  return { elements, windows: state.windows, menu: state.menu };
}

function matches(item, { role, name, text, value, exact }) {
  const match = (s, needle) => exact ? s === needle : s?.includes(needle);
  const editor = ["textarea", "textfield"].includes(role) && [roles.textarea, roles.textfield].includes(item.role);
  return (!role || item.role === roles[role] || editor) && (name == null || match(item.label, name)) &&
    (text == null || match(item.label, text) || match(item.value, text)) &&
    (value == null || item.value === String(value));
}

// The windows a person sees as the app's: its documents first, then titled panels such as Quick Look's.
async function documents() {
  const { windows } = await call("windows");
  const shown = windows.filter(w => w.visible && w.alpha > 0 && !w.sheet);
  return [...shown.filter(w => w.document), ...shown.filter(w => !w.document && w.titled)];
}

class App {
  constructor(window) {
    this.window = window;
    this.refs = new Map();
  }

  // This window's elements plus the app's popovers, menus, sheets and panels, as a person sees them over it.
  async read() {
    const state = await snapshot();
    const items = state.elements.filter(item => item.window_id === this.window.number || !item.document);
    for (const item of items) this.refs.set(item.element_token, item);
    this.title = items.find(item => item.role === roles.window && item.window_id === this.window.number)?.label;
    return items.filter(item => !hidden(item));
  }

  async getState({ query } = {}) {
    const all = await this.settled(null, 12);
    let elements = all;
    if (query) {
      // Targeted reads keep ancestors, including the native menu around a matched item.
      const kept = new Set();
      for (const item of all) {
        if (matches(item, { text: query })) {
          for (let node = item; node; node = parents.get(node)) kept.add(node);
        }
      }
      elements = all.filter(item => kept.has(item));
    }
    const tree_markdown = elements.map(({ role, value, label }) =>
      role + (value == null ? "" : ` = ${JSON.stringify(value)}`) + (label ? ` (${label})` : "")).join("\n");
    return { pid, window_id: this.window.number, window_title: this.title ?? this.window.title, elements, tree_markdown,
      truncated: false };
  }

  // Answers once two reads in a row agree, so a flow never measures a view mid-animation.
  async query(selector) {
    return this.settled(all => this.select(all, selector), 25);
  }

  async settled(pick, reads) {
    let last, items;
    for (let i = 0; i < reads; i++) {
      const all = await this.read();
      items = pick ? pick(all) : all;
      // AX frames jitter in the sixth decimal; half a point is a real move.
      const seen = JSON.stringify(items.map(item => [item.role, item.label, item.value, item.enabled, item.selected,
        item.frame && ["x", "y", "w", "h"].map(k => Math.round(item.frame[k] * 2))]));
      if (seen === last) break;
      last = seen;
      await sleep(40);
    }
    return items;
  }

  select(all, selector) {
    let items = all.filter(item => matches(item, selector));
    if (selector.windowOnly) items = items.filter(item => item.window_id === this.window.number);
    if (selector.nth != null) return items.slice(selector.nth, selector.nth + 1);
    // An exact row such as "Model" precedes a partial match such as the "Models" sidebar tab.
    if (selector.name && !selector.exact) {
      const rank = item => item.label === selector.name ? 0 : item.label.startsWith(selector.name) ? 1 : 2;
      items.sort((a, b) => rank(a) - rank(b));
    }
    return items;
  }

  async waitFor(selector, options = {}) {
    const end = Date.now() + (options.timeout_ms ?? selector.timeout_ms ?? 5000);
    do {
      const items = await this.query(selector);
      if (selector.gone ? !items.length : items.length) return items[0];
      await sleep(80);
    } while (Date.now() < end);
    // Near misses help tell a renamed control from a missing one.
    const needle = selector.name ?? selector.text;
    const near = needle == null || selector.gone ? [] : (await this.read()).filter(item => item.label.includes(needle) ||
      String(item.value ?? "").includes(needle)).slice(0, 6).map(({ role, label, value }) => ({ role, label, value }));
    const menu = selector.role === "menuitem" ? (await snapshot()).menu : undefined;
    throw new Error(`Timeout waiting for ${JSON.stringify(selector)}` + (near.length ? `; near: ${JSON.stringify(near)}` : "") +
      (selector.role === "menuitem" ? `; tracking menu: ${JSON.stringify(menu?.map(row => row.title) ?? null)}` : ""));
  }

  async target(selector) {
    if (typeof selector === "string") {
      const item = this.refs.get(selector);
      if (!item) throw new Error("Unknown element token");
      return this.settle(item, row => row.role === item.role && row.label === item.label);
    }
    if (!selector) {
      const fields = (await this.read()).filter(item => item.focused && [roles.textfield, roles.textarea].includes(item.role));
      if (fields.length !== 1) throw new Error("Expected a single focused editor");
      return fields[0];
    }
    const item = await this.waitFor(selector);
    return this.settle(item, row => matches(row, selector) && !hidden(row));
  }

  // The channel answers in milliseconds, faster than panels slide in; act once the element has stopped
  // moving and sits in view, as a person would, scrolling it into view first when it is out of sight.
  async settle(item, same) {
    if (item.menu || item.panel) return item;
    let reveals = 0, last;
    for (let i = 0; i < 60; i++) {
      await sleep(i ? 40 : 0);
      const all = await this.read();
      const rows = all.filter(same);
      const next = rows.find(row => row.element_token === item.element_token) ??
        rows.sort((a, b) => distance(a, item) - distance(b, item))[0];
      if (!next) return item;
      const still = next.frame && item.frame && ["x", "y", "w", "h"].every(k => Math.abs(next.frame[k] - item.frame[k]) < 0.5);
      item = next;
      // The whole window calm too, so nothing is still closing or sliding when the click lands; a view that
      // never stops animating gets half a second.
      const seen = signature(all);
      const calm = seen === last || i >= 10;
      last = seen;
      if (!still || !calm || !item.frame) continue;
      if (item.offscreen) {
        if (reveals++ >= 16) throw new Error(`Still offscreen: ${item.label} ${JSON.stringify({ frame: item.frame, area: item.area, window: this.window.frame })}`);
        await this.reveal(item);
        continue;
      }
      if (item.role === roles.menuitem || !item.document || inside(item.frame, this.window.frame) ||
          overlap(item.frame, item.area)) return item;
    }
    return item;
  }

  // A key with no target waits, as a click does, until nothing in the window is still changing.
  async calm() {
    let last;
    for (let i = 0; i < 10; i++) {
      const seen = signature(await this.read());
      if (seen === last) break;
      last = seen;
      await sleep(40);
    }
    return null;
  }

  async reveal(item) {
    if (item.actions.includes("AXScrollToVisible")) {
      await call("press", { token: item.element_token, action: "AXScrollToVisible" });
      await sleep(80);
      const after = (await this.read()).find(row => row.element_token === item.element_token ||
        (row.role === item.role && row.label === item.label));
      if (after && !after.offscreen) return;
    }
    // Toward the element, from the middle of the area that hides it.
    const { area, frame } = item;
    const below = frame.y > area.y + area.h, right = frame.x > area.x + area.w;
    const horizontal = frame.y + frame.h > area.y && frame.y < area.y + area.h;
    const gap = horizontal ? (right ? frame.x - area.x - area.w : area.x - frame.x - frame.w)
      : (below ? frame.y - area.y - area.h : area.y - frame.y - frame.h);
    const points = Math.max(24, Math.min(600, gap + (horizontal ? frame.w : frame.h) + 24));
    hooked("reveal-scroll");
    if (!item.scroller && !overlap(area, this.window.frame))
      throw new Error(`No way to scroll to ${item.label} ${JSON.stringify({ frame, area })}`);
    await call("scroll", { token: item.scroller, x: area.x + area.w / 2, y: area.y + area.h / 2, horizontal,
      points: (horizontal ? right : below) ? -points : points });
    await sleep(120);
  }

  async press(item) {
    if (item.menu) {
      hooked("menu-choose");
      const [index, sub] = item.element_token.slice(5).split(".").map(Number);
      return call("menu", sub == null ? { op: "choose", index } : { op: "choose", index, sub });
    }
    if (item.panel) {
      hooked("panel-cancel");
      return call("panel", { op: "cancel" });
    }
    if (item.web) hooked("web-press");
    return call("press", { token: item.element_token });
  }

  // A row the app rebuilt between the read and the press is gone (AX error -25202); press what is there now.
  async click(selector) {
    for (let attempt = 0; ; attempt++) {
      try { return await this.clickOnce(selector); }
      catch (error) {
        if (attempt >= 2 || !String(error.message).includes("(-25202)")) throw error;
        hooked("stale-retry");
        if (typeof selector === "string") {
          const item = this.refs.get(selector);
          selector = { role: Object.keys(roles).find(key => roles[key] === item.role), name: item.label, exact: true };
        }
      }
    }
  }

  async clickOnce(selector) {
    const item = await this.target(selector);
    if ([roles.menubutton, roles.popupbutton].includes(item.role)) {
      const triggers = (await snapshot()).elements.filter(e => e.label === `Test menu: ${item.label}` &&
        (e.window_id === this.window.number || !e.document));
      if (triggers.length > 1) throw new Error(`Ambiguous menu: ${item.label}`);
      if (triggers.length) return this.openTestMenu(triggers[0]);
    }
    return this.press(item);
  }

  async openMenu(selector) {
    const item = await this.target(selector);
    const buttons = (await snapshot()).elements.filter(b => b.role === roles.button && b.label.startsWith("Test menu: ") &&
      (b.label === `Test menu: ${item.label}` || item.label.startsWith(b.label.slice("Test menu: ".length) + ", ")));
    if (buttons.length !== 1) throw new Error(`Expected one test menu for ${item.label}, got ${buttons.length}`);
    return this.openTestMenu(buttons[0]);
  }

  // The menu opens on the next turn of the app's run loop; return once it is tracking, as a person sees it open.
  // A trigger in a row the app rebuilt meanwhile opens nothing, so press the current one again.
  async openTestMenu(trigger) {
    hooked("test-menu");
    for (let attempt = 0; ; attempt++) {
      const reply = await call("press", { token: trigger.element_token });
      for (let i = 0; i < 30; i++) {
        if ((await snapshot()).menu) return reply;
        await sleep(50);
      }
      const again = (await snapshot()).elements.find(e => e.label === trigger.label &&
        (e.window_id === this.window.number || !e.document));
      if (attempt >= 2 || !again) return reply;
      hooked("test-menu-retry");
      trigger = again;
    }
  }

  async typeText(text, selector) {
    const item = await this.target(selector);
    if (item.web) hooked("web-type");
    return call("type", { token: item.element_token, text });
  }

  async setValue(selector, value) {
    const item = await this.target(selector);
    if (item.web) throw new Error("Web fields take typeText");
    if (!item.focused && [roles.textfield, roles.textarea].includes(item.role))
      await call("set", { token: item.element_token, attribute: "AXFocused", value: true });
    return call("set", { token: item.element_token, value: String(value) });
  }

  async pressKey(key, selector) {
    const item = selector ? await this.target(selector) : await this.calm();
    const reply = await call("key", item ? { key, token: item.element_token } : { key });
    if (reply.route === "dropdown") hooked("dropdown-key");
    return reply;
  }

  // VerifyScroll's route, as the old driver took: 24 points a step, with the began and ended notifications.
  async scroll(selector, direction, amount) {
    const item = await this.target(selector);
    if (!item.frame) throw new Error(`No location for ${item.label}`);
    hooked("verify-scroll");
    return call("scroll", { token: item.role === roles.scrollarea ? item.element_token : item.scroller,
      x: item.frame.x + item.frame.w / 2, y: item.frame.y + item.frame.h / 2,
      horizontal: direction === "left" || direction === "right",
      points: 24 * amount * (direction === "up" || direction === "left" ? 1 : -1) });
  }
}

function signature(items) {
  return JSON.stringify(items.map(item => [item.role, item.label, item.enabled,
    item.frame && ["x", "y", "w", "h"].map(k => Math.round(item.frame[k] * 2))]));
}

function distance(a, b) {
  return a.frame && b.frame ? Math.abs(a.frame.x - b.frame.x) + Math.abs(a.frame.y - b.frame.y) : 0;
}

const listed = w => ({ ...w, pid, id: w.number, window_id: w.number, app_name: appName, is_on_screen: w.visible,
  accessible: true, is_focused: w.key, bounds: { x: w.frame.x, y: w.frame.y, width: w.frame.w, height: w.frame.h } });

const cua = {
  sleep,
  async listWindows() { return (await documents()).map(listed); },
  async getApp(target) {
    if (typeof target === "string" ? target !== appName : target.pid !== pid) throw new Error("Unowned app");
    const windows = await documents();
    const window = target.windowId ? windows.find(w => w.number === target.windowId) : windows[0];
    if (!window) throw new Error(`No window for ${appName}`);
    return new App(window);
  },
  async call(command, args = {}) {
    switch (command) {
      case "list_windows": return { windows: await this.listWindows() };
      case "get_window_state": return (await this.getApp({ pid: args.pid, windowId: args.window_id })).getState(args);
      case "list_apps": return { apps: [{ name: appName, pid, launch_path: bundle }] };
      case "launch_app":
        if (args.name !== bundle) throw new Error("Unowned bundle");
        hooked("new-window");
        return call("reopen");
      default: throw new Error(`Unsupported call: ${command}`);
    }
  },
};

async function main() {
  if (!socketPath || !Number.isInteger(pid) || pid <= 0 || !/^Polymux \d+( Fixture)?$/.test(appName))
    throw new Error("Expected an isolated Polymux instance");
  const state = await call("active");
  if (state.pid !== pid) throw new Error(`The channel belongs to pid ${state.pid}, not ${pid}`);
  const AsyncFunction = (async () => {}).constructor;
  const run = new AsyncFunction("cua", readFileSync(0, "utf8"));
  const value = await run(cua);
  const { counts, isActive } = await call("active");
  // Alert sheets whose activation the app dropped in this part.
  const sheets = (counts["sheet-activation"] ?? 0) - (state.counts["sheet-activation"] ?? 0);
  if (sheets > 0) stats.hooks["sheet-activation"] = sheets;
  return { value, counts, isActive };
}
main().then(({ value, counts, isActive }) => {
  process.stdout.write(JSON.stringify({ ok: true, value, stats, counts, isActive }));
}, async error => {
  let counts;
  try { counts = (await call("active")).counts; } catch {}
  process.stdout.write(JSON.stringify({ ok: false, error: error.stack, stats, counts }));
  process.exitCode = 1;
}).finally(() => socket?.end());
