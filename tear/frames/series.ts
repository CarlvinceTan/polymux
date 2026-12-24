// Assertions over a frame series recorded by the app's DEBUG frame sampler (see tear/channel.md).
// Pure functions over plain JSON: no app, no Tear import, so they unit-test with `bun test`.

export interface Rect { x: number; y: number; w: number; h: number }
export interface ViewSample extends Rect {
  /** Layer opacity times every ancestor's. */
  a: number;
  /** Net transform: translation and scale only (rotation is reported as `r`, radians). */
  tx: number; ty: number; sx: number; sy: number; r: number;
  hidden: boolean;
}
export interface Frame {
  /** Milliseconds since the sampler started, from the display link's timestamp. */
  t: number;
  views: Record<string, ViewSample>;
  scroll: Record<string, { x: number; y: number }>;
  window: { w: number; h: number; safe: { t: number; l: number; b: number; r: number } };
  focus: string | null;
}
export type Series = Frame[];

/** Motion the app is *meant* to make. Everything outside these windows must sit still or follow layout. */
export interface Motion {
  ids: string[];
  /** Window in sampler milliseconds; give the animation's duration plus a frame or two of slack. */
  from: number;
  to: number;
  /** If set, the first listed property must move one way only inside the window. */
  monotonic?: { prop: "x" | "y" | "w" | "h" | "a"; dir: 1 | -1 };
}
/** Durations from `Motion.swift`: the classes DESIGN.md allows. */
export const MOTION_MS = { quick: 160, move: 220, page: 320, fade: 200 } as const;

export interface Violation { rule: string; id: string; frame: number; t: number; detail: string }

const EPS = 0.01;
const inside = (m: Motion | undefined, id: string, t: number) =>
  !!m && m.ids.includes(id) && t >= m.from && t <= m.to;
const active = (motions: Motion[], id: string, t: number) => motions.some(m => inside(m, id, t));
const ids = (s: Series) => [...new Set(s.flatMap(f => Object.keys(f.views)))];
const num = (v: ViewSample, p: "x" | "y" | "w" | "h" | "a") => v[p];
const edge = (v: ViewSample) => ({ l: v.x + v.tx, t: v.y + v.ty, r: v.x + v.tx + v.w * v.sx, b: v.y + v.ty + v.h * v.sy });

/**
 * No element jumps: between consecutive frames, an element outside an expected motion moves
 * at most `max` pt. During a continuous window resize, pass the resize step in `follow` so an
 * edge that tracks the window edge (up to `follow` per frame) isn't flagged.
 */
export function noJump(s: Series, o: { max: number; follow?: number; motions?: Motion[]; only?: string[] }): Violation[] {
  const out: Violation[] = [];
  const motions = o.motions ?? [];
  for (let i = 1; i < s.length; i++) {
    for (const id of o.only ?? ids(s)) {
      const a = s[i - 1].views[id], b = s[i].views[id];
      if (!a || !b || a.hidden || b.hidden) continue;
      if (active(motions, id, s[i].t) || active(motions, id, s[i - 1].t)) continue;
      const ea = edge(a), eb = edge(b);
      const d = Math.max(Math.abs(ea.l - eb.l), Math.abs(ea.t - eb.t), Math.abs(ea.r - eb.r), Math.abs(ea.b - eb.b));
      const allowed = o.max + (o.follow ?? 0);
      if (d > allowed + EPS) {
        const geometry = ({ window: w }: Frame) => `${w.w}x${w.h} (safe top ${w.safe.t})`;
        const detail = `moved ${d.toFixed(1)} pt in one frame (allowed ${allowed}); ` +
          `left ${ea.l} -> ${eb.l}, top ${ea.t} -> ${eb.t}, right ${ea.r} -> ${eb.r}, bottom ${ea.b} -> ${eb.b}, ` +
          `window ${geometry(s[i - 1])} -> ${geometry(s[i])}`;
        out.push({ rule: "no-jump", id, frame: i, t: s[i].t, detail });
      }
    }
  }
  return out;
}

/** No reverse motion: inside a monotonic motion window the property never goes back by more than `tol`. */
export function monotonic(s: Series, motions: Motion[], tol = 0.5): Violation[] {
  const out: Violation[] = [];
  for (const m of motions) {
    if (!m.monotonic) continue;
    for (const id of m.ids) {
      let prev: number | undefined;
      for (let i = 0; i < s.length; i++) {
        const v = s[i].views[id];
        if (!v || s[i].t < m.from || s[i].t > m.to) continue;
        const now = num(v, m.monotonic.prop);
        if (prev !== undefined && (now - prev) * m.monotonic.dir < -tol)
          out.push({ rule: "no-reverse", id, frame: i, t: s[i].t, detail: `${m.monotonic.prop} went ${prev.toFixed(1)} -> ${now.toFixed(1)} against ${m.monotonic.dir > 0 ? "increase" : "decrease"}` });
        prev = now;
      }
    }
  }
  return out;
}

/** No overshoot: no listed element leaves the window (or the safe area when `safe`), except ids that bleed on purpose. */
export function noOvershoot(s: Series, o: { only: string[]; safe?: boolean; tol?: number; bleed?: string[] }): Violation[] {
  const out: Violation[] = [];
  const tol = o.tol ?? 0.5;
  s.forEach((f, i) => {
    const { w, h, safe } = f.window;
    const box = o.safe ? { l: safe.l, t: safe.t, r: w - safe.r, b: h - safe.b } : { l: 0, t: 0, r: w, b: h };
    for (const id of o.only) {
      const v = f.views[id];
      if (!v || v.hidden || v.a <= 0 || o.bleed?.includes(id)) continue;
      const e = edge(v);
      if (e.l < box.l - tol || e.t < box.t - tol || e.r > box.r + tol || e.b > box.b + tol)
        out.push({ rule: "overshoot", id, frame: i, t: f.t, detail: `(${e.l.toFixed(1)},${e.t.toFixed(1)})-(${e.r.toFixed(1)},${e.b.toFixed(1)}) outside ${o.safe ? "safe area" : "window"} ${box.r.toFixed(0)}x${box.b.toFixed(0)}` });
    }
  });
  return out;
}

/** No flicker: opacity never swings across the visible threshold twice within `frames` frames, outside a fade. */
export function noFlicker(s: Series, o: { frames?: number; motions?: Motion[]; only?: string[] } = {}): Violation[] {
  const out: Violation[] = [];
  const span = o.frames ?? 4;
  for (const id of o.only ?? ids(s)) {
    const vis = s.map(f => { const v = f.views[id]; return !!v && !v.hidden && v.a > 0.5; });
    for (let i = 1; i < s.length; i++) {
      if (active(o.motions ?? [], id, s[i].t)) continue;
      // on -> off -> on (or off -> on -> off) inside the span, in a window the app didn't ask to animate
      if (vis[i - 1] !== vis[i] && vis.slice(i + 1, i + 1 + span).includes(vis[i - 1]))
        out.push({ rule: "flicker", id, frame: i, t: s[i].t, detail: `visibility toggled ${vis[i - 1]}->${vis[i]} and back within ${span} frames` });
    }
  }
  return out;
}

/** Settles: after `afterMs`, every listed element holds still (no oscillation) to within `tol`. */
export function settles(s: Series, o: { afterMs: number; only?: string[]; tol?: number }): Violation[] {
  const out: Violation[] = [];
  const tol = o.tol ?? 0.25;
  const tail = s.map((f, i) => ({ f, i })).filter(({ f }) => f.t >= o.afterMs);
  for (const id of o.only ?? ids(s)) {
    let prev: ReturnType<typeof edge> | undefined;
    for (const { f, i } of tail) {
      const v = f.views[id];
      if (!v || v.hidden) continue;
      const e = edge(v);
      if (prev && Math.max(Math.abs(e.l - prev.l), Math.abs(e.t - prev.t), Math.abs(e.r - prev.r), Math.abs(e.b - prev.b)) > tol)
        out.push({ rule: "unsettled", id, frame: i, t: f.t, detail: `still moving after ${o.afterMs} ms` });
      prev = e;
    }
  }
  return out;
}

/** No content behind the notch or home indicator: listed elements stay inside the safe area; backgrounds are exempt. */
export function safeContent(s: Series, content: string[], tol = 0.5): Violation[] {
  return noOvershoot(s, { only: content, safe: true, tol }).map(v => ({ ...v, rule: "behind-system-ui" }));
}

/** Sibling text must not overlap, and ids listed in `noTruncation` must not clip. Reads the settled frame. */
export interface TextProbe { id: string; frame: Rect; truncated: boolean; parent?: string }
export function textLayout(probes: TextProbe[], o: { noTruncation?: string[] } = {}): Violation[] {
  const out: Violation[] = [];
  for (const p of probes) if (p.truncated && o.noTruncation?.includes(p.id))
    out.push({ rule: "truncated", id: p.id, frame: -1, t: -1, detail: "text is truncated" });
  for (let i = 0; i < probes.length; i++) for (let j = i + 1; j < probes.length; j++) {
    const a = probes[i], b = probes[j];
    if (a.parent !== b.parent) continue;
    const ox = Math.min(a.frame.x + a.frame.w, b.frame.x + b.frame.w) - Math.max(a.frame.x, b.frame.x);
    const oy = Math.min(a.frame.y + a.frame.h, b.frame.y + b.frame.h) - Math.max(a.frame.y, b.frame.y);
    if (ox > 1 && oy > 1) out.push({ rule: "text-overlap", id: `${a.id}|${b.id}`, frame: -1, t: -1, detail: `overlap ${ox.toFixed(1)}x${oy.toFixed(1)} pt` });
  }
  return out;
}

/** Focus and scroll position survive: compare the settled frame before a resize with the one after. */
export function preserved(before: Frame, after: Frame, o: { scrollTol?: number; scrollIds?: string[] } = {}): Violation[] {
  const out: Violation[] = [];
  if (before.focus !== after.focus)
    out.push({ rule: "focus-lost", id: String(before.focus), frame: -1, t: after.t, detail: `focus ${before.focus} -> ${after.focus}` });
  for (const id of o.scrollIds ?? Object.keys(before.scroll)) {
    const a = before.scroll[id], b = after.scroll[id];
    if (a && b && Math.abs(a.y - b.y) > (o.scrollTol ?? 1))
      out.push({ rule: "scroll-lost", id, frame: -1, t: after.t, detail: `offset ${a.y.toFixed(1)} -> ${b.y.toFixed(1)}` });
  }
  return out;
}

/** Reduce Motion: inside a window that would animate, nothing may take intermediate positions. */
export function instantUnderReduceMotion(s: Series, motions: Motion[], tol = 0.5): Violation[] {
  const out: Violation[] = [];
  for (const m of motions) for (const id of m.ids) {
    const xs = s.filter(f => f.t >= m.from && f.t <= m.to && f.views[id]).map(f => edge(f.views[id]!));
    if (!xs.length) continue;
    const first = xs[0], last = xs[xs.length - 1];
    const mid = xs.filter(e => [e.l, e.t].some((v, k) => { const lo = Math.min([first.l, first.t][k], [last.l, last.t][k]); const hi = Math.max([first.l, first.t][k], [last.l, last.t][k]); return v > lo + tol && v < hi - tol; }));
    if (mid.length) out.push({ rule: "animated-under-reduce-motion", id, frame: -1, t: m.from, detail: `${mid.length} intermediate frame(s) while Reduce Motion is on` });
  }
  return out;
}

export const report = (v: Violation[]) =>
  v.slice(0, 5).map(x => `${x.rule} ${x.id} @frame ${x.frame} (${x.t.toFixed(0)} ms): ${x.detail}`).join("; ") + (v.length > 5 ? `; +${v.length - 5} more` : "");
