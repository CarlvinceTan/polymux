import { describe, expect, test } from "bun:test";
import * as F from "./series";
import { SyntheticApp, WINDOW_MIN } from "./synthetic";

const v = (x: number, y = 0, extra: Partial<F.ViewSample> = {}): F.ViewSample =>
  ({ x, y, w: 100, h: 40, a: 1, tx: 0, ty: 0, sx: 1, sy: 1, r: 0, hidden: false, ...extra });
const frame = (t: number, views: Record<string, F.ViewSample>, over: Partial<F.Frame> = {}): F.Frame =>
  ({ t, views, scroll: {}, window: { w: 400, h: 800, safe: { t: 50, l: 0, b: 34, r: 0 } }, focus: null, ...over });

describe("rules over hand-made series", () => {
  test("a teleport is a jump, a tracked edge is not", () => {
    const jump = [frame(0, { a: v(0) }), frame(16, { a: v(1) }), frame(33, { a: v(60) })];
    expect(F.noJump(jump, { max: 1 })).toHaveLength(1);
    expect(F.noJump(jump, { max: 1, follow: 60 })).toHaveLength(0);
  });
  test("an expected motion window is not flagged", () => {
    const s = [frame(0, { a: v(0) }), frame(16, { a: v(40) }), frame(33, { a: v(0) })];
    expect(F.noJump(s, { max: 1, motions: [{ ids: ["a"], from: 0, to: 40 }] })).toHaveLength(0);
  });
  test("reverse motion in a monotonic window", () => {
    const s = [frame(0, { a: v(0) }), frame(16, { a: v(10) }), frame(33, { a: v(4) })];
    const m: F.Motion = { ids: ["a"], from: 0, to: 40, monotonic: { prop: "x", dir: 1 } };
    expect(F.monotonic(s, [m])).toHaveLength(1);
  });
  test("overshoot outside the window and the safe area", () => {
    const s = [frame(0, { a: v(350) }), frame(16, { c: v(0, 5) })];
    expect(F.noOvershoot(s, { only: ["a"] })).toHaveLength(1);
    expect(F.safeContent(s, ["c"])).toHaveLength(1); // top inset is 50
  });
  test("flicker: visible, hidden, visible within a few frames", () => {
    const s = [0, 1, 2, 3, 4, 5].map(i => frame(i * 16, { a: v(0, 0, { a: i === 2 ? 0 : 1 }) }));
    expect(F.noFlicker(s)).toHaveLength(1);
  });
  test("a settled element that keeps moving is flagged", () => {
    const s = [0, 1, 2, 3].map(i => frame(100 + i * 16, { a: v(i % 2 ? 0 : 3) }));
    expect(F.settles(s, { afterMs: 100 }).length).toBeGreaterThan(0);
  });
  test("focus and scroll must survive", () => {
    const a = frame(0, {}, { focus: "composer", scroll: { t: { x: 0, y: 200 } } });
    const b = frame(9, {}, { focus: null, scroll: { t: { x: 0, y: 0 } } });
    expect(F.preserved(a, b).map(x => x.rule).sort()).toEqual(["focus-lost", "scroll-lost"]);
  });
  test("text: overlap and truncation", () => {
    const p: F.TextProbe[] = [
      { id: "title", frame: { x: 0, y: 0, w: 100, h: 20 }, truncated: false, parent: "row" },
      { id: "sub", frame: { x: 50, y: 10, w: 100, h: 20 }, truncated: true, parent: "row" },
    ];
    expect(F.textLayout(p, { noTruncation: ["sub"] }).map(x => x.rule).sort()).toEqual(["text-overlap", "truncated"]);
  });
});

describe("the synthetic app", () => {
  const run = (bug?: string) => {
    const app = new SyntheticApp(bug);
    app.run({ op: "resize", to: WINDOW_MIN + 4, step: 1 });
    app.run({ op: "resize", to: WINDOW_MIN - 4, step: 1 });
    return app.last;
  };
  test("passes the frame rules when correct", () => {
    const r = run();
    expect(F.noJump(r.frames, { max: 1, follow: 1, only: ["chat"] })).toHaveLength(0);
  });
  test("the planted teleport is caught", () => {
    const r = run("teleport");
    const v = F.noJump(r.frames, { max: 1, follow: 1, only: ["chat"] });
    expect(v).toHaveLength(1);
    expect(v[0].detail).toContain("48");
  });
  test("sidebar collapse is monotonic and instant under Reduce Motion", () => {
    const a = new SyntheticApp();
    a.run({ op: "sidebar" });
    const c = a.last;
    expect(F.monotonic(c.frames, c.motions)).toHaveLength(0);
    expect(c.frames.filter(f => f.t <= c.motions[0].to).length).toBeGreaterThan(8);
    a.run({ op: "reduceMotion", on: true });
    a.run({ op: "sidebar" });
    const r = a.last;
    expect(F.instantUnderReduceMotion(r.frames, r.motions)).toHaveLength(0);
  });
});
