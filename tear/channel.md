# Driving the app: transport, environment control and the frame sampler

Status per piece is marked **built**, **designed** (needs lane 3's `E2EChannel.swift`/`e2e/desktop.cjs`
on this branch before it can be written) or **blocked** (see the end).

## Transport

Tear is pinned to **0.4.0** (`tear/package.json`; run `node_modules/.bin/tear`, the global one is
0.3.1). 0.4.0 adds loopback TCP `--listen`, the per-run dial-in token and a generic mobile host (PRs #1,
#47), which 0.3.1 lacked, so a Swift `TearHost` could now dial from the simulator. A dialed-in host still
serves the whole test, so the choices and the frame assertions would have to be compiled into the app.

**Chosen: a TypeScript test with a local host that is a client of the app's DEBUG channel.**

```
tear test (Bun, tear/*.tear.ts)  --local host-->  Channel client  --JSON lines-->  app (DEBUG only)
   choices, act, reply, check                       tear/lib/channel.ts            E2EChannel (+ new commands)
   frame assertions (frames/series.ts)
```

| Platform | Channel | Who listens |
| --- | --- | --- |
| macOS | the existing unix socket `<data dir>/e2e.sock` (lane 3's `E2EChannel`) | app |
| iPhone / iPad simulator | **loopback TCP**: the test process listens on `127.0.0.1:0` and passes `POLYMUX_E2E_ADDR=127.0.0.1:PORT` and a per-run token to the app; the app dials in. The simulator shares the Mac's loopback. | test process |

Why this over the documented alternative (Swift `TearHost` dialing `tear test --listen`):

- no Swift package dependency in the app, no Package.resolved churn, nothing outside DEBUG;
- assertions are TypeScript and unit-test without a build (`bun test tear/frames`);
- keeps the test in TypeScript where the frame series is easiest to assert on;
- the same client code drives Mac and iOS; only the dial direction differs.

The cost: tear's replay repeats *its choices*, not the app's timing (true of any real-UI host), and the
Channel client must make each trial start from known state (`reset`: below). The alternative stays
viable if a newer Tear is adopted; the frame `Series` JSON is the same either way.

Each trial: start an isolated Rust server (`tear/run.sh`, fresh data dir, ports `:0`), point the app at
it, wait for `ready`, run actions, `close` kills the server by PID. One shared prebuilt app per platform
(`POLYMUX_E2E_PREBUILT=1`, `POLYMUX_E2E_APP=<shared .app>`), copied per instance by `scripts/run.sh`
(about 86 MB each on macOS); iOS reuses one installed build in one simulator device with a separate
app container per slice.

## Channel additions (DEBUG only, `#if DEBUG`)

New commands on the app's channel; all reply `{ok:true,…}` or `{error}`. **Designed**: they extend
lane 3's file, so they land after it, as new small files plus one hook line.

| Command | Does | Notes |
| --- | --- | --- |
| `window` `{w,h}` | set content size now (macOS `setContentSize`; iOS scene container clamp) | no mouse, no activation |
| `resize` `{from,to,step,axis}` | step the size one `step` per display-link tick and reply when done | continuous resize; the sampler runs alongside |
| `fullscreen` `{on}` | `toggleFullScreen` (macOS) | waits for the transition notification |
| `orient` `{o}` | iOS: `requestGeometryUpdate` interface orientation | headless; no UI |
| `container` `{w}` | iOS: clamp the root to a width and override `horizontalSizeClass` (compact below 507 pt) | simulates Split View / Slide Over / Stage Manager widths |
| `env` `{appearance, reduceMotion, contrast, typeSize}` | DEBUG overrides read by `Motion`, colour code and Dynamic Type | **overrides, not system settings** (those need a permission or focus) |
| `focus` `{id}` / `focus` `{next:true}` | move first responder by accessibility id / tab order | |
| `reset` | back to the shell with the open chat cleared, keyboard closed, panels closed | trial start |
| `frames` `{op:"start",ids,scroll,max}` / `{op:"stop"}` / `{op:"dump"}` | the sampler below | |
| `probe` `{ids}` | settled snapshot of text elements: frame, truncated, parent | for `textLayout` |

macOS appearance needs no override: the app has its own Appearance setting (`AppearanceView`); the
channel sets it in the instance's isolated preferences.

## Frame sampler

One DEBUG class (`FrameSampler`), one instance per window/scene, driven by the display:

- macOS: `NSView.displayLink(target:selector:)` (the app targets macOS 27, so no `CVDisplayLink`);
- iOS: `CADisplayLink` on the main run loop in `.common` mode, so scrolling doesn't pause it.

Every tick it appends one `Frame` (the JSON shape in `frames/series.ts`):

```
{ t, window:{w,h,safe}, focus, views:{ <accessibilityIdentifier>:{x,y,w,h,a,tx,ty,sx,sy,r,hidden} },
  scroll:{ <id>:{x,y} } }
```

- It walks the view hierarchy once per tick for the requested ids (`start.ids`, defaulting to every
  element with an identifier; the default is capped at 64) and records the **presentation layer**
  (`layer.presentation()`), so in-flight Core Animation and SwiftUI-driven motion show what is on
  screen, not the model value. Frames are in window coordinates; `a` multiplies ancestors' opacity.
- Scroll offsets come from `NSScrollView.contentView.bounds.origin` / `UIScrollView.contentOffset`
  for views whose id is in `start.scroll`.
- Memory is bounded (`max` frames, default 1800 = 30 s at 60 Hz; older frames drop, with a counter).
- `dump` returns the series in chunks under the 1 MiB line cap and clears it.
- It never posts events, never activates the app and reads only.

The sampler measures *the display link's cadence too*: a gap above 2× the frame interval is recorded as
a `drop` and the assertions tolerate a configurable number (a debug build can stall).

### Classifying expected motion

The model, not the app, declares what should move. When an action will animate, it returns a
`Motion` window (`ids`, `from`, `to`, optional `monotonic`) built from `MOTION_MS`
(quick 160, move 220, page 320, fade 200) plus two frames of slack. Under Reduce Motion the window
is checked with `instantUnderReduceMotion` instead (no intermediate positions). Continuous resize
declares `follow = step` so an edge that tracks the window isn't a jump.

### Assertions (`frames/series.ts`, **built**, 11 unit tests, `bun test tear/frames`)

| Rule | Function | Flags |
| --- | --- | --- |
| No element jumps or teleports | `noJump` | >`max` pt (+`follow`) between consecutive frames outside an expected motion |
| No reverse motion | `monotonic` | property moves against `dir` by more than 0.5 pt in a window |
| No overshoot | `noOvershoot` | edge outside window (or safe area); `bleed` ids exempt |
| No flicker | `noFlicker` | visibility toggles and returns within 4 frames outside a fade |
| No oscillation after settling | `settles` | edge still moving after `afterMs` |
| Nothing behind notch / home indicator | `safeContent` | content ids leave the safe area (backgrounds exempt by not being listed) |
| No truncation / overlap | `textLayout` | listed ids truncated; sibling text frames overlap >1 pt |
| Focus and scroll preserved | `preserved` | focus id changed, or scroll offset moved >1 pt across a resize |
| Reduce Motion honoured | `instantUnderReduceMotion` | intermediate positions inside a motion window |

## What is proven so far

`frames/synthetic.tear.ts` runs these assertions over a synthetic layout engine (not the app), with a
plantable bug (a 48 pt layout snap at the 780 pt minimum). It proves the assertion → shrink →
replay-token pipeline, `--twice` and revert. It is **not** evidence about any platform; see
`guide.md` for the commands and the actual output.

## Blocked

- **iPad**: iOS 27.1, the only installed runtime, offers no iPad device type. The iOS 27.3 runtime
  (8.4 GiB) would leave less than the 25 GiB disk reserve.

The Mac model (`models/15-mac-frames.tear.ts`) and the iPhone model (`models/16-touch-frames.tear.ts`
on a throwaway device from `sim.sh create`) run. On iOS the app dials in through `E2EDial`, its server
address points at a closed port (the simulator shares the Mac's loopback), and SwiftUI exposes its
elements to the sampler only with application accessibility on, which `sim.sh create` sets.
