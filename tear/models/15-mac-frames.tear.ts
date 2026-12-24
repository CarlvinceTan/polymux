// Slice 15, pass 1: continuous window resize on the real macOS app, frame by frame, with the frame rules
// asserted over the DEBUG sampler's series. One isolated instance per host process (tear/lib/instance.ts),
// driven through the DEBUG channel; no outside driver, no focus. `--bug-name layout-jump` asks the DEBUG
// resize command to snap the window 48 pt wider for one frame at 790 pt: a planted fault in
// the app's DEBUG driver (E2EGeometry.swift), not in product code.
import { assert, choice, host, test, type Choice } from "@anomaly/tear/mbt";
import { Channel } from "../lib/channel";
import { instance } from "../lib/instance";
import * as F from "../frames/series";

const IDS = ["@AXSplitGroup", "@AXOutline=Sidebar", "@AXSplitter", "@AXButton=New Bot"];
const THRESHOLD = 780;

type Act = { op: "resize"; to: number; step: number } | { op: "reset" };
interface App { c: Channel; bug?: string; last: F.Series; width: number; height: number; minW: number }
interface Snap { width: number; height: number; minW: number }

const mac = host<App, Act, { steps: number; width: number; height: number }, Snap>({
  async open(ctx) {
    const inst = await instance();
    const c = await Channel.unix(inst.sock);
    // The window opens at the screen's size after a moment; wait for it to settle, then start at 1060.
    await new Promise(r => setTimeout(r, 1500));
    await c.call("window", { w: 1060, h: 760 });
    await c.call("env", { appearance: "light", reduceMotion: false });
    let w = (await c.call("window", { w: 1060, h: 760 })).window;
    // The minimum width is briefly 0 at launch until the sidebar sets it; start from the settled value.
    for (let i = 0; i < 50 && w.minW < 1; i++) {
      await new Promise(r => setTimeout(r, 100));
      w = (await c.call("size")).window;
    }
    return { c, bug: ctx.bug, last: [], width: w.w, height: w.h, minW: w.minW };
  },
  async act(a, action) {
    if (action.op === "reset") {
      const w = (await a.c.call("window", { w: 1060, h: 760 })).window;
      a.width = w.w; a.height = w.h; a.minW = w.minW; a.last = [];
      return { steps: 0, width: a.width, height: a.height };
    }
    await a.c.call("frames", { op: "start", ids: IDS, scroll: [], max: 3000 });
    const r = await a.c.call("resize", { to: action.to, step: action.step, bug: a.bug }, 60_000);
    // Hold a few frames so settling is part of the series.
    await new Promise(res => setTimeout(res, 400));
    await a.c.call("frames", { op: "stop" });
    const series: F.Series = [];
    for (let from = 0; ; from += 150) {
      const d = await a.c.call("frames", { op: "dump", from, count: 150 });
      series.push(...d.frames);
      if (!d.more) break;
    }
    a.last = series;
    // Read the window after the hold: the app may still correct it once the resize command has replied.
    const w = (await a.c.call("size")).window;
    a.width = w.w; a.height = w.h; a.minW = w.minW;
    // The resize ticks are deterministic; the display samples during the 400 ms hold are not.
    return { steps: r.frames, width: a.width, height: a.height };
  },
  observe: a => ({ width: a.width, height: a.height, minW: a.minW }),
  close: a => a.c.close(),
});

export default test<Act, { belowMinimum: boolean }, { mac: typeof mac }>({
  id: "mac-frames",
  maxSteps: 6,
  hosts: { mac },
  state: () => ({ belowMinimum: false }),
  cover: { "below-minimum": 0 },
  choices(w): Choice<Act>[] {
    const at = w.snapshots.mac?.width ?? 1060;
    // One point per frame near the minimum; long resizes go faster so each act stays within Tear's 10 s call limit.
    const near = (to: number) => (Math.abs(at - to) > 200 ? 8 : 1);
    const options: Choice<Act>[] = [
      ...(at > THRESHOLD + 1 ? [choice<Act>({ op: "resize", to: THRESHOLD + 1, step: near(THRESHOLD + 1) }, 3)] : []),
      choice<Act>({ op: "resize", to: THRESHOLD - 1, step: near(THRESHOLD - 1) }, 2),
      choice<Act>({ op: "resize", to: 1060, step: 4 }, 2),
      choice<Act>({ op: "resize", to: 1440, step: 8 }, 1),
      choice<Act>({ op: "reset" }, 1),
    ];
    return options;
  },
  act(w, a) { w.hosts.mac.send(a); },
  reply(w, sent, reply) {
    const a = sent.action as Act;
    if (a.op !== "resize") return;
    // A width resize never changes the height, including when the app clamps to its minimum width.
    const height = (reply as { height: number }).height;
    assert(height === 760, "keeps-height", `height ${height} after resizing the width to ${a.to}`);
    const frames = w.apps.mac.last;
    if (a.to < THRESHOLD) w.state.belowMinimum = true;
    // Keep wall-clock timestamps and display-link sample indices out of the replay transcript.
    const fail = (rule: string, v: F.Violation[]) =>
      assert(v.length === 0, rule, v.length ? `target ${a.to}: ${v[0].id} ${v[0].detail}` : "");
    assert(frames.length > 5, "sampled", `only ${frames.length} frames were sampled`);
    // The edge may follow the window by the step per frame (plus one frame of rounding); more is a jump.
    fail("no-jump", F.noJump(frames, { max: 2, follow: a.step + 1, only: ["@AXSplitGroup", "@AXSplitter"] }));
    fail("settles", F.settles(frames, { afterMs: (frames[frames.length - 1]?.t ?? 0) - 200, only: ["@AXOutline=Sidebar", "@AXSplitGroup"], tol: 1 }));
    fail("no-flicker", F.noFlicker(frames, { only: ["@AXOutline=Sidebar", "@AXButton=New Bot"] }));
  },
  check(w) {
    const s = w.snapshots.mac;
    if (w.state.belowMinimum) w.collect("below-minimum");
    assert(s.width >= s.minW - 0.5, "width-at-or-above-minimum", `content width ${s.width} below the window minimum ${s.minW}`);
  },
});
