// A stand-in for the app's frame sampler: a tiny deterministic layout engine that emits the same
// Frame records the real DEBUG sampler does. It proves the assertion + replay pipeline; it is NOT
// evidence about any platform. The bug "teleport" plants a layout snap at the 780 pt minimum.
import { MOTION_MS, type Frame, type Motion, type Series } from "./series";

export const SIDEBAR = 320, CHAT_MIN = 424, WINDOW_MIN = 780, FRAME_MS = 1000 / 60;

export type Action =
  | { op: "resize"; to: number; step: number }
  | { op: "sidebar" }
  | { op: "reduceMotion"; on: boolean };

export interface Result { frames: Series; motions: Motion[]; resize?: { from: number; to: number; step: number } }

const easeOut = (p: number) => 1 - Math.pow(1 - p, 3);

export class SyntheticApp {
  /** The last action's frames; kept here so replies stay small. */
  last: Result = { frames: [], motions: [] };
  width = 1060; height = 760; sidebarOpen = true; reduceMotion = false; clock = 0;
  constructor(private bug?: string) {}

  private layout(w: number): Frame["views"] {
    const left = this.sidebarOpen ? SIDEBAR : 0;
    let chatX = left;
    // Planted bug: below the minimum the chat column snaps 48 pt instead of tracking the window.
    if (this.bug === "teleport" && w <= WINDOW_MIN) chatX += 48;
    const view = (x: number, y: number, ww: number, hh: number) =>
      ({ x, y, w: ww, h: hh, a: 1, tx: 0, ty: 0, sx: 1, sy: 1, r: 0, hidden: false });
    return {
      sidebar: view(this.sidebarOpen ? 0 : -SIDEBAR, 0, SIDEBAR, this.height),
      chat: view(chatX, 0, Math.max(CHAT_MIN, w - left), this.height),
      composer: view(chatX + 12, this.height - 56, Math.max(CHAT_MIN, w - left) - 24, 44),
    };
  }
  private frame(views: Frame["views"], w: number): Frame {
    const f: Frame = { t: this.clock, views, scroll: { transcript: { x: 0, y: 120 } }, window: { w, h: this.height, safe: { t: 0, l: 0, b: 0, r: 0 } }, focus: "composer" };
    this.clock += FRAME_MS;
    return f;
  }

  run(a: Action): { frames: number } {
    return { frames: (this.last = this.record(a)).frames.length };
  }

  record(a: Action): Result {
    const frames: Frame[] = [];
    const motions: Motion[] = [];
    if (a.op === "reduceMotion") { this.reduceMotion = a.on; frames.push(this.frame(this.layout(this.width), this.width)); return { frames, motions }; }
    if (a.op === "resize") {
      const from = this.width, dir = Math.sign(a.to - from);
      for (let w = from; w !== a.to; w += dir * Math.min(a.step, Math.abs(a.to - w))) {
        this.width = w + dir * Math.min(a.step, Math.abs(a.to - w));
        frames.push(this.frame(this.layout(this.width), this.width));
      }
      for (let i = 0; i < 20; i++) frames.push(this.frame(this.layout(this.width), this.width)); // hold
      return { frames, motions, resize: { from, to: a.to, step: a.step } };
    }
    // Sidebar collapse or expand.
    const opening = !this.sidebarOpen, start = this.clock;
    const span = this.reduceMotion ? 0 : MOTION_MS.move;
    const steps = Math.max(1, Math.ceil(span / FRAME_MS));
    motions.push({ ids: ["sidebar", "chat", "composer"], from: start, to: start + span + 2 * FRAME_MS,
      monotonic: { prop: "x", dir: opening ? 1 : -1 } });
    this.sidebarOpen = opening;
    for (let i = 1; i <= steps; i++) {
      const p = this.reduceMotion ? 1 : easeOut(i / steps);
      const views: Frame["views"] = {};
      const before = this.layoutWith(!opening);
      const after = this.layoutWith(opening);
      for (const id of Object.keys(after)) {
        const b = before[id], e = after[id];
        views[id] = { ...e, x: b.x + (e.x - b.x) * p, w: b.w + (e.w - b.w) * p };
      }
      frames.push(this.frame(views, this.width));
    }
    for (let i = 0; i < 20; i++) frames.push(this.frame(this.layout(this.width), this.width));
    return { frames, motions };
  }
  private layoutWith(open: boolean): Frame["views"] {
    const was = this.sidebarOpen; this.sidebarOpen = open;
    const v = this.layout(this.width); this.sidebarOpen = was; return v;
  }
}
