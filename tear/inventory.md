# Inventory: targets, screens, rules

What the sweep covers, with the intended behaviour and where it comes from. Revision `227132db`
(`port/rust-onto-dev`). `DESIGN.md` is short and has no sizes or motion numbers; the numbers below
come from the code and are the thing the frame assertions check. Where DESIGN.md has a rule it is
quoted by section.

## Targets

| Target | Where | Notes |
| --- | --- | --- |
| **macOS** app | `apps/Polymux/Polymux.xcodeproj`, SDK `macosx`, deployment 27.0 | One resizable `WindowGroup` plus the Settings scene. |
| **iPhone** app | same target, `iphoneos`/`iphonesimulator`, family 1 | Portrait and landscape; compact width. |
| **iPad** app | same target, family 1,2 | All four orientations (`INFOPLIST_KEY_UISupportedInterfaceOrientations_iPad`); regular and compact width. |
| Call Live Activity | `apps/Polymux/Call`, app extension, iPhone only | Out of the sweep: no window; covered by a static render check. |
| Mac Catalyst, visionOS | none | `SUPPORTS_MACCATALYST = NO`, no xros platform in `Package.swift`. |

`Package.swift` platforms are `.iOS("27.0")`, `.macOS("27.0")`; there is a single app scheme. The
native Hub UI (`Views` and `Hub/`) is inventoried and **parked**: its fate is undecided, so no sweep
slice invests in it (see the Hub rows below and `coverage.md`).

## Window and size rules (from code)

| Rule | Value | Source |
| --- | --- | --- |
| Chat column minimum | 424 pt | `PaneWidth.chat` |
| Window minimum width | `max(780, 424 + sidebar + panel)`, where sidebar is 0 when collapsed or collapsing, else its width; panel 0 when closed | `ShellView.minimumWidth`, `SidebarLimits` sets `contentMinSize.width` and grows the window to it |
| Window minimum height | 720 (chat), 520 (setup) | `WindowFill` |
| Default size | 1060×760 scene hint; `WindowFill` then opens at the screen's visible size | `PolymuxApp`, `WindowFill` |
| Sidebar width | 260–400, initial 320 | `SidebarWidth` |
| Profile / plugin panel | 300–480, default 480 | `PaneWidth.profileMin/profile` |
| Resulting widest minimum | 400 + 424 + 480 = **1304** (sidebar widest, panel open) | derived |
| Setup window | fixed smaller size, `contentMinSize` 720×520 | `WindowFill(setup: true)` |
| Compact width (iOS) | `horizontalSizeClass == .compact` | `ShellView`, `ChatPane`, `PanelPresentation`, `SettingsView` |
| iPhone chrome | `TabView` when the account has plugin tabs; otherwise the shell | `ShellView.usesTabBar` |
| Panels on iOS | compact *page* panel → `fullScreenCover`; otherwise `sheet` with `presentationDetents([.height(PanelSize.maximumHeight)])` | `PanelPresentation` |
| Settings on iPhone | rows list, then a page (`listing`); regular width shows the two-pane form | `SettingsView.compact/listing` |
| Keyboard | `Keyboard.close()` runs when the place or a panel changes | `ShellView.onChange(place)`, `PanelPresentation` |
| Safe areas | transcript and composer extend under top/bottom (`ignoresSafeArea`); `safeAreaInset` carries the composer | `ChatPane`, `ShellView` |

Layout thresholds to hit at ±1 pt on macOS: 780, and for each panel/sidebar state the computed
minimum (collapsed sidebar + panel = 904; default sidebar + panel = 1224; widest = 1304), plus the
chat-column floor 424. Fullscreen enter/exit changes the minimum (`WindowFill` skips fullscreen).

iPad widths: the OS gives compact width below roughly 507 pt (slide over, 1/3 split on smaller iPads)
and regular above. The sweep drives these as **simulated container widths** (see `channel.md`); real
Split View, Slide Over and Stage Manager aren't scriptable headless.

## Motion rules (from `Views/Motion.swift`, which DESIGN.md defers to via "native components")

Every animation uses one of these and none plays under Reduce Motion (`Animation.unless(reduced)`).

| Name | Curve / time | Used for |
| --- | --- | --- |
| `instant` | linear 0 | what arrives under the pointer |
| `quick` | easeOut 0.16 s | hover, fades, small state changes |
| `move` | cubic (0.22,1,0.36,1) 0.22 s (`columnTime`) | panels, columns, anything across the window; the sidebar's AppKit animation stays in step |
| `page` | same curve 0.32 s | a page pushed or popped in a panel |
| `fade` | easeInOut 0.2 s | content arriving or leaving on its own |

`EdgeSlide` offsets the profile panel by `(1-progress)*width`, with glass inside recomputed per frame.
These windows are what the frame assertions classify as *expected motion* (`MOTION_MS` in
`frames/series.ts`); everything outside them must sit still or follow layout.

## DESIGN.md rules the sweep checks

| Section | Rule | Check |
| --- | --- | --- |
| Responsiveness | Optimistic UI, rollback on failure | model reply checks (state vs server) |
| Data | Cached content first, then refresh; loaded content stays viewable offline | relaunch / offline models |
| Status and errors | One quiet app-wide offline status; one short line beside a failed action; no retry buttons, no alerts for recoverable failures | snapshot of status elements; no alert windows |
| Status and errors | Placeholders and empty states centred, name the state only | frame check: empty-state element centred in its container; text probe has no sentence-length copy |
| Components | Button labels one word (two if ambiguous) | text probe over buttons |
| Text | No `fixedSize` on text in a flexible row; settings have no explanatory text | `textLayout`: no truncation/overlap in rows at min widths |

## Screens, panels and states

Each row is a surface the sweep must reach, with the sizes it must be checked at. "Fix" = reachable on
the DEBUG fixture server (`--verify-*` flags exist for 71 of these states); "Live" = against a real
isolated Rust server.

| # | Surface | Platforms | Reached by | Sizes of interest |
| --- | --- | --- | --- | --- |
| 1 | Setup / onboarding (steps, providers, Ollama) | M, iPh, iPad | Fix `--verify-onboarding`, Live `@fresh` | Mac 720×520; iPhone both orientations |
| 2 | Permissions grant window | M only | Fix `--verify-permissions` | NSPanel, borderless; fixed size |
| 3 | Sidebar: chats, pins (grid), sections, markers, previews, drag/drop, search field | all | Live, Fix `--verify-pins/-markers/-sidebar-*` | 260/320/400; collapsed; iPad rotation |
| 4 | Sidebar collapse / expand (stage machine) | M (iPad: split view column) | Fix `--verify-sidebar-collapsed` | animation 0.22 s |
| 5 | Chat pane: header, transcript, jump-to-latest, scroll-date, composer, reply preview, drafts, attachments menu, camera sheet (iOS) | all | Live, Fix | min 424; keyboard up on iOS |
| 6 | Message rows: text, media grid, gallery/modal, audio, HTML cards, reactions, quotes, warnings | all | Fix `--verify-media-*/-cards/-card-*` | widths 320–1300 |
| 7 | Turn states: working, thinking, streaming, tools, blocked, approvals, choice/credential/vault cards, errors/notices/recovered | all | Fix `--verify-actions/-busy/-blocked/-approval/-credentials/-reply-*` + fake LLM live | reflow while streaming |
| 8 | Profile panel (Mac side panel 300–480; iPhone page/sheet), plugin panel | M side panel; iOS sheet/cover | Fix `--verify-profile-*` | EdgeSlide, resize with panel |
| 9 | New bot, new group, group editor, recipient field, avatar picker, mentions | all | Fix `--verify-new-*`-flows, Live | modal sizes; iPhone sheet |
| 10 | Search panel and results | all | Fix `--verify-search-slow` | |
| 11 | Settings: General, Models, Voice, Providers (+login, keys, order, removal), Network, Vault, Plugins, Shortcuts, Updates | M scene; iOS list/page | Fix `--verify-settings*`, `--verify-providers*`, `--verify-network*` | iPhone list→page; Mac two-pane |
| 12 | Networks / pairing / move server / devices | all | Fix `--verify-network*`, `--verify-servers`, two-server flows | |
| 13 | Plugins: tabs, switcher, layout editor, badges, brands, web view, settings | all | Fix `--verify-plugins*` | iPhone tab bar vs sidebar switcher |
| 14 | Voice overlay, dictation, call readiness | all | Fix `--verify-voice/-call-ready` | max 400 wide overlay |
| 15 | Dropdowns / context menus / row menus / share menu | all | Fix `fixture-dropdowns` | |
| 16 | **Native Hub UI** (mail, threads, spaces, accounts, compose, create, search, tools, WeChat) | all | Fix `--verify-hub-*` | **PARKED**: undecided; not in any slice |
| 17 | Updates (Sparkle) | M only | Fix `fixture-updates` | |
| 18 | Call Live Activity | iPhone | extension | out of scope |

Transitions to cover: launch → onboarding → shell; chat select; sidebar collapse/expand; profile
panel open/close/resize; page push/pop in panels; sheet/cover present/dismiss; settings list→page;
tab switch (iPhone); keyboard show/hide (composer, search, panels); window resize (continuous);
rotation; size-class change (iPad); fullscreen enter/exit (Mac); relaunch/crash restore.

## Environment axes and how each is driven

| Axis | macOS | iPhone / iPad simulator |
| --- | --- | --- |
| Appearance | the app's own Appearance setting (`AppearanceView`: system/light/dark via `preferredColorScheme`) in the isolated instance's prefs | `simctl ui appearance` (needs CoreSimulator) or the same in-app setting |
| Reduce Motion | **DEBUG override** `E2EEnvironment.reduceMotion` injected into `accessibilityReduceMotion` (system setting needs a permission/focus) | `simctl ui` has no switch; DEBUG override |
| Increase Contrast | DEBUG override into `colorSchemeContrast` | `simctl ui increase_contrast` or DEBUG override |
| Dynamic Type | n/a (macOS has none) | `simctl ui content_size` or DEBUG `dynamicTypeSize` override |
| Window size | DEBUG `setContentSize` per frame (no mouse, no focus) | DEBUG container clamp + trait override; orientation via `requestGeometryUpdate`/`simctl` |
| Keyboard | first-responder moves via the channel | software keyboard show/hide via first responder; hardware-keyboard toggle is a simulator menu: not available |
| Focus moves | `makeFirstResponder` via the channel | `becomeFirstResponder` via the channel |

## Hub rows (parked)

`Views/*` and `Hub/*` carry the native Hub UI; its e2e flows (`fixture-hub*`) are listed in
`slices.md` under *Parked* and excluded from every slice. The Hub plugin (`plugins/hub`) is out of
this branch.
