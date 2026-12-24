// Slice 15 on iPhone and iPad simulators: rotation, Dynamic Type and (iPad) multitasking widths on the real
// app, frame by frame. TEAR_SIM names a throwaway booted simulator (tear/sim.sh create) and TEAR_APP the
// simulator build; each trial reinstalls it for a clean container, and it dials this host's loopback listener
// (E2EDial.swift). The simulator shares the Mac's loopback, so the app's server address points at a closed
// port: it must never reach a server running on this Mac. It shows the pairing screen, found by label.
import { assert, choice, host, test, type Choice } from "@anomaly/tear/mbt";
import { spawnSync } from "node:child_process";
import { Channel } from "../lib/channel";
import * as F from "../frames/series";

const SIM = process.env.TEAR_SIM ?? "";
const BUILD = process.env.TEAR_APP ?? "";
const APP = "com.flarehq.polymux.app.test.tear";
const SCRIPT = new URL("../sim.sh", import.meta.url).pathname;
const IPAD = process.env.TEAR_TOUCH === "ipad";
const CONTENT = ["@=Connect to Your Server", "@=Connect", "@=Skip for now"];
const pause = (ms: number) => new Promise(r => setTimeout(r, ms));

type Orientation = "portrait" | "landscapeLeft" | "landscapeRight";
type Act =
  | { op: "orient"; o: Orientation }
  | { op: "type"; size: "large" | "xxxLarge" | "accessibility3" }
  | { op: "width"; to: number | null };
interface App { c: Channel; last: F.Series; w: number; h: number }
interface Snap { w: number; h: number }

function run(command: string, args: string[], env: Record<string, string> = {}) {
  const r = spawnSync(command, args, { env: { ...process.env, ...env }, encoding: "utf8" });
  if (r.status !== 0) throw new Error(`${command} ${args[0]} failed: ${r.stderr}`);
}

function launch(address: string, token: string) {
  // simctl install sometimes aborts its connection (POSIX 53) straight after an uninstall; it succeeds on retry.
  for (let attempt = 1; ; attempt++) {
    spawnSync("xcrun", ["simctl", "uninstall", SIM, APP]);
    try { run(SCRIPT, ["install", SIM, BUILD]); break; } catch (e) { if (attempt === 3) throw e; }
  }
  run("xcrun", ["simctl", "launch", SIM, APP], {
    SIMCTL_CHILD_POLYMUX_E2E_ADDR: address, SIMCTL_CHILD_POLYMUX_E2E_TOKEN: token,
    SIMCTL_CHILD_POLYMUX_LISTEN: "127.0.0.1:1",
  });
}

async function sampled(a: App, run: () => Promise<unknown>, holdMs: number) {
  await a.c.call("frames", { op: "start", ids: CONTENT, scroll: [], max: 3000 });
  await run();
  await pause(holdMs);
  await a.c.call("frames", { op: "stop" });
  const series: F.Series = [];
  for (let from = 0; ; from += 150) {
    const d = await a.c.call("frames", { op: "dump", from, count: 150 });
    series.push(...d.frames);
    if (!d.more) break;
  }
  a.last = series;
  const w = (await a.c.call("size")).window;
  a.w = w.w; a.h = w.h;
}

const touch = host<App, Act, Snap, Snap>({
  async open() {
    if (!SIM || !BUILD) throw new Error("set TEAR_SIM to a booted throwaway simulator's UDID and TEAR_APP to the simulator build");
    const l = await Channel.listen();
    launch(l.address, l.token);
    const c = await l.accepted(30_000);
    // Launch settles in a moment; start every trial portrait, at the default type size.
    await pause(1500);
    const app: App = { c, last: [], w: 0, h: 0 };
    await sampled(app, () => c.call("orient", { o: "portrait" }), 1200);
    return app;
  },
  async act(a, action) {
    if (action.op === "orient") await sampled(a, () => a.c.call("orient", { o: action.o }), 1500);
    else if (action.op === "type") await sampled(a, () => a.c.call("env", { typeSize: action.size }), 800);
    else if (action.to === null) await sampled(a, () => a.c.call("container", {}), 800);
    else {
      const to = action.to;
      await sampled(a, () => a.c.call("resize", { to, step: 8 }, 30_000), 500);
    }
    return { w: a.w, h: a.h };
  },
  observe: a => ({ w: a.w, h: a.h }),
  close: a => a.c.close(),
});

export default test<Act, { orientation: Orientation; type: string }, { touch: typeof touch }>({
  id: IPAD ? "ipad-frames" : "iphone-frames",
  maxSteps: 6,
  hosts: { touch },
  state: () => ({ orientation: "portrait", type: "large" }),
  cover: { landscape: 0, "large-type": 0 },
  choices(): Choice<Act>[] {
    return [
      choice<Act>({ op: "orient", o: "portrait" }),
      choice<Act>({ op: "orient", o: "landscapeLeft" }),
      choice<Act>({ op: "orient", o: "landscapeRight" }),
      choice<Act>({ op: "type", size: "large" }),
      choice<Act>({ op: "type", size: "xxxLarge" }),
      choice<Act>({ op: "type", size: "accessibility3" }),
      ...(IPAD ? [320, 507, 700].map(to => choice<Act>({ op: "width", to })).concat([choice<Act>({ op: "width", to: null })]) : []),
    ];
  },
  act(w, a) {
    if (a.op === "orient") w.state.orientation = a.o;
    if (a.op === "type") w.state.type = a.size;
    w.hosts.touch.send(a);
  },
  reply(w, sent) {
    const a = sent.action as Act;
    const frames = w.apps.touch.last;
    const tag = JSON.stringify(a);
    const fail = (rule: string, v: F.Violation[]) =>
      assert(v.length === 0, rule, v.length ? `${tag}: ${v[0].id} ${v[0].detail}` : "");
    assert(frames.length > 5, "sampled", `only ${frames.length} frames were sampled`);
    const settled = frames.slice(-1);
    const missing = CONTENT.filter(id => !settled[0]?.views[id]);
    assert(missing.length === 0, "found", `${tag}: not on screen: ${missing.join(", ")}`);
    fail("inside-safe-area", F.safeContent(settled, CONTENT));
    fail("settles", F.settles(frames, { afterMs: (frames[frames.length - 1]?.t ?? 0) - 200, only: CONTENT, tol: 1 }));
    fail("no-flicker", F.noFlicker(frames, { only: CONTENT }));
  },
  check(w) {
    const s = w.snapshots.touch;
    const wide = w.state.orientation !== "portrait";
    if (wide) w.collect("landscape");
    if (w.state.type !== "large") w.collect("large-type");
    assert(wide ? s.w > s.h : s.h > s.w, "orientation", `${w.state.orientation} but the window is ${s.w}x${s.h}`);
  },
});
