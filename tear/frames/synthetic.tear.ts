// Pass 1 over the SYNTHETIC frame source: resize sequences, sidebar toggles and Reduce Motion, with
// frame assertions after every action. `--plant-bug` makes the layout snap at the 780 pt minimum.
// The same assertions run over the real app's frame series in tear/mac.tear.ts and tear/ios.tear.ts.
import { assert, choice, host, test, type Choice } from "@anomaly/tear/mbt";
import * as F from "./series";
import { SyntheticApp, WINDOW_MIN, type Action } from "./synthetic";

const app = host<SyntheticApp, Action, { frames: number }, { width: number; sidebarOpen: boolean }>({
  open: ctx => new SyntheticApp(ctx.bug),
  act: (a, action) => a.run(action),
  observe: a => ({ width: a.width, sidebarOpen: a.sidebarOpen }),
});

export default test<Action, { reduce: boolean }, { app: typeof app }>({
  id: "frames-synthetic",
  maxSteps: 10,
  hosts: { app },
  state: () => ({ reduce: false }),
  choices(w): Choice<Action>[] {
    const at = w.snapshots.app?.width ?? 1060;
    return [
      // Threshold +-1 pt, the minimum, a wide window and a narrow-to-wide sweep: one pt per frame.
      choice<Action>({ op: "resize", to: WINDOW_MIN + 1, step: 1 }, 3),
      choice<Action>({ op: "resize", to: WINDOW_MIN, step: 1 }, 3),
      choice<Action>({ op: "resize", to: WINDOW_MIN - 1, step: 1 }, 1),
      choice<Action>({ op: "resize", to: at < 1200 ? 1440 : 900, step: 20 }, 2),
      choice<Action>({ op: "sidebar" }, 2),
      choice<Action>({ op: "reduceMotion", on: !w.state.reduce }, 1),
    ];
  },
  act(w, a) {
    if (a.op === "reduceMotion") w.state.reduce = a.on;
    w.hosts.app.send(a);
  },
  reply(w, sent) {
    const r = w.apps.app.last;
    const frames = r.frames, reduce = w.state.reduce;
    const fail = (rule: string, v: F.Violation[]) => assert(v.length === 0, rule, F.report(v));
    const follow = r.resize?.step ?? 0;
    // Layout may move an edge by the resize step per frame; anything beyond that is a jump.
    fail("no-jump", F.noJump(frames, { max: 1, follow, motions: r.motions, only: ["chat", "composer"] }));
    fail("settles", F.settles(frames, { afterMs: frames[frames.length - 10]?.t ?? 0, only: ["chat", "composer", "sidebar"] }));
    fail("no-overshoot", F.noOvershoot(frames, { only: ["chat", "composer"], tol: 1 }));
    fail("monotonic", F.monotonic(frames, r.motions));
    if (reduce) fail("instant-under-reduce-motion", F.instantUnderReduceMotion(frames, r.motions));
    void sent;
  },
  check(w) {
    assert((w.snapshots.app?.width ?? WINDOW_MIN) >= 0, "width-sane", "width went negative");
  },
});
