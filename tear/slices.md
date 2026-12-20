# Sweep ownership

One section per worker. The first line lists existing Mac E2E scripts by stem.
Keep those scripts as examples, not model results. Each numbered rule adds a
race to generate on real data. Run `python3 tear/matrix.py` to check ownership;
add `--csv` to expand every cell or `--slice 04 --csv` for one worker.

Each race starts on **every** combination, not a pairwise sample:

- Mac at the minimum and 1440 pt; iPhone portrait and landscape; iPad narrow
  split view and full width. Record actual sizes. Use light and dark in each.
- Fresh client/cache or rich history (paged messages, duplicate names, media,
  long text). Independently seed zero or multiple providers, bots and plugins.
  Rich with no bots means other data such as sections, devices and saved settings.
- One isolated Rust server or two linked ones. Phones and tablets are clients,
  never asked to host the server. Start before or after client onboarding.

These are **starting** states. Where a control is absent, assert its empty or
unavailable state first, then reach the precondition through normal setup. No
silent skips. Under each race also interrupt with offline/reconnect, a stale
response, resize/rotation and background/restore. Inspect focus, clipping,
keyboard/safe areas, Back, selection, rollback and cached content after settling.
On Mac include hover, context menus, drag/drop and Reduce Motion where available
without changing the user's preferences. On touch include interactive dismissal,
split-view transitions and software keyboard changes. Use named local disposable
Hub, mail and plugin services, never personal bridges. An assigned cell is a plan,
not evidence: log unsupported hardware or unavailable test services as blocked.

## 01 Launch and navigation
fresh setup-resume relaunch fixture-launch fixture-startup fixture-onboarding fixture-window-reopen fixture-site smoke

1. Kill during first setup; resume the last confirmed step without a second default bot.
2. Delete the default bot then reconnect twice; a previously used profile stays empty.
3. Restore cached chats before a slow handshake; never show another server's selection.
4. Background during a deep link then reopen; exactly one destination wins, with a working Back route.
5. Resize or rotate while dismissing setup; the selected chat survives and no invisible modal traps input.

## 02 Sidebar and search
sections section-bot unassigned fixture-sidebar fixture-markers fixture-sidebar-preview fixture-sidebar-reveal search fixture-search-keys fixture-search-loading

1. Race two pin and move writes; settled sections, placements and order equal the server, with each chat once.
2. Delete a section mid-drop; no dangling membership and counts still sum to live chats.
3. Switch while a reply streams; preview stays on the last finished message and waiting beats unread.
4. Change queries before the first page arrives; late hits never enter the new list or steal selection.
5. Reveal, collapse and navigate during cache refresh; the chosen result opens its exact message even after reordering.

## 03 Bots and groups
empty-groups group random-name fixture-new-bot fixture-new-group fixture-avatar-picker fixture-avatar-stacks fixture-avatars fixture-mentions

1. Submit twice through a slow create; one bot, one direct chat and one stable generated name.
2. Crash between recipient edits; restore each selected ID once, never substitute a namesake.
3. Delete a recipient during group creation; reject stale membership or persist only a valid group.
4. Rename while inserting a mention; the sent identity follows the selected member, not the row index.
5. Change avatar during group activity and reopen; the saved design survives and independent working states stay distinct.

## 04 Composer and outbox
chat composer-keyboard draft-resume fixture-draft fixture-composer-layout fixture-attachment-menu fixture-replies fixture-unsent fixture-reply-stack

1. Switch chats while autosave is pending; text, quote and attachments return only to their original chat.
2. Type while a slow send acknowledges; only the submitted draft clears, including across relaunch.
3. Race Return with reconnect retry; one server acceptance and one bubble per client ID.
4. Delete an unsent item as connectivity returns; no phantom resend after a confirmed cancellation.
5. Drop files while switching and expanding the keyboard; destination and caret stay put, Escape dismisses only the top layer.

## 05 Transcript and media
replies fixture-history fixture-chat fixture-chat-place fixture-scroll-latest fixture-reaction-menu fixture-media fixture-media-dismiss fixture-gallery-scroll

1. Paginate while streaming and deduplicate by ID; sequences stay ordered and the reading anchor stays visible.
2. Jump to a quoted older message during cache refresh; highlight the right row once.
3. Toggle a reaction twice while its first acknowledgement is delayed; final membership agrees with the server.
4. Open a media item as gallery order changes; preview, share and download retain the attachment ID.
5. Dismiss a preview while a file finishes loading; preserve scroll position and never resurrect a closed viewer.

## 06 Turns and tasks
fixture-actions fixture-status-text fixture-reply-error fixture-reply-notice fixture-reply-recovered fixture-tasks fixture-task-threads fixture-blocked

1. Race steer against stop and final chunk; one terminal state per turn and each accepted instruction accounted for.
2. Reconnect during retry after a provider cut; no duplicate assistant completion for one direct send.
3. Deliver an old status after a new turn starts; it never replaces the current activity line.
4. Finish a child while cancelling its parent; task IDs stay unique and never become top-level chats.
5. Recover while dismissing an error; clear the resolved warning without rewriting history or hiding a new failure.

## 07 Approvals and private data
fixture-approval fixture-gate fixture-gate-race fixture-gate-replay fixture-credentials fixture-permissions vault vault_browser vault_kdbx vault_notes vault_passkey vault_values

1. Answer from two devices while cancelling the turn; each approval resolves at most once, with one visible outcome.
2. Drop an answer acknowledgement; a retry cannot repeat a granted effect or erase a pending question.
3. Remove a permission during a prompt; later requests cannot reuse revoked scope.
4. Race private-field replacement with a stale editor; saved values never appear in snapshots, logs or reopened forms.
5. Cancel a synthetic KDBX import during a notes edit; no partial duplicates and unrelated notes survive.

## 08 Profile and capabilities
instructions profile-text mute fixture-inline-text fixture-profile fixture-profile-empty fixture-profile-layout fixture-profile-loading fixture-profile-offline fixture-profile-sync fixture-profile-tools

1. Rename locally while another client updates instructions; both unrelated fields survive refresh.
2. Type spaces during autosave acknowledgements; committed text and the live caret never regress.
3. Change chats while tools are loading; delayed capability rows stay with their owner.
4. Disconnect during mute, then relaunch; show the committed state or roll back the failed edit.
5. Remove a tool connection while expanded; no stale callable tools, duplicate rows or stuck loading state.

## 09 Providers and routing
providers provider-keys provider-models provider-order provider-picker provider-removal provider-scroll fixture-providers setup-ollama not-set

1. Connect and remove the same test endpoint concurrently; exactly the surviving account IDs are selectable.
2. Reorder while discovery is pending; account grouping and persisted provider order agree.
3. Bulk-disable filtered models during refresh; hidden models obey the same operation.
4. Remove the active provider while remapping a bot; preserve a valid binding or show Not set, never silently route elsewhere.
5. Cancel setup during a slow response; no duplicate connection, stored secret readback or surprise navigation.

## 10 Models and voice
fallbacks model-label model-picker reasoning fixture-model-levels media-models voice-model voice-fallbacks fixture-call-readiness fixture-dictation fixture-dictation-text fixture-dictation-settings

1. Change model as levels refresh; the selected level is supported and labels never change routing IDs.
2. Race bot override and global default saves; an explicit override survives restart.
3. Fail a model while editing fallback order; each attempt uses a valid configured target without a loop.
4. End dictation while switching chats; final text lands once in its original draft, not the next one.
5. Disconnect voice during readiness changes; no phantom active call, duplicate capture or loss of media preferences.

## 11 Settings and panels
settings settings-menus settings-pages settings-search shortcuts fixture-dropdowns fixture-panel-close fixture-panel-width fixture-updates

1. Save unrelated settings concurrently from two clients; neither acknowledged write disappears after refresh.
2. Change theme while resizing an open panel; controls remain reachable, bounded and attached to the right page.
3. Navigate Back during asynchronous search; stale results do not reopen a dismissed page.
4. Record a shortcut while resetting mappings; no duplicate assignment or accidental global dispatch.
5. Close settings while an update check fails; no new modal, stale progress or lost chat selection.

## 12 Networks and transfer
join-empty join-keeps join-merge join-setup merge move servers fixture-servers fixture-pairing

1. Submit an invite twice during reconnect; one linked network, never a duplicate placeholder server.
2. Cancel or expire pairing while switching; the existing token and selected network remain usable.
3. Interrupt a move after transfer but before acknowledgement; retry leaves one authoritative copy of each chat.
4. Merge while both sides contain namesakes; IDs and message counts reconcile without loss or duplication.
5. Leave during refresh; no cross-network draft, selection or cached content leaks into the remaining server.

## 13 Devices and plugins
fixture-devices fixture-devices-slow fixture-devices-failed fixture-devices-stale fixture-status fixture-plugin-settings fixture-plugin-badges fixture-plugin-brands fixture-plugin-layout fixture-plugin-preview fixture-plugins

1. Remove a device during a presence refresh; old results never re-add it as online.
2. Disconnect and reconnect twice; one outage indicator, cached presence marked stale until refreshed.
3. Install or remove a local plugin during a running turn; one registration at most and no repeated tool effect.
4. Reorder while uninstalling; Chats remains reachable and no dangling badge or scoped button survives.
5. Preview layout during an external save; Cancel discards only preview edits and preserves the committed layout.

## 14 Cards and embedded content
fixture-card-cases fixture-card-kit fixture-cards fixture-plugin-web fixture-plugin-web-noclose

1. Submit a card from two views; one linked answer, and unrelated form values survive a chat switch.
2. Resize during delayed web content insertion; focus stays on the active form and no controls overflow the viewport.
3. Remove a plugin while its web panel loads; late callbacks cannot reopen the panel or target a replacement.
4. Toggle a reaction or quote during timeline refresh; identity and reply destination survive reordering.
5. Pause a voice note while switching sources; discard sends nothing and a confirmed send creates one attachment.

## 15 Mac geometry and motion
-

1. Resize frame by frame through every layout threshold ±1 pt (780, 904, 1224, 1304, chat floor 424); no element jumps, the window never shrinks below its computed minimum, and the selected chat, focus and scroll anchor survive.
2. Collapse and expand the sidebar, open and close the profile panel, push and pop a panel page; each moves monotonically within its Motion window (0.22 s, 0.32 s) and settles.
3. Enter and leave fullscreen during streaming and during a panel transition; no layout oscillation after settling and the minimum width is re-applied.
4. Switch Reduce Motion and Increase Contrast mid-transition (DEBUG override); nothing animates after the switch and text stays legible and untruncated.
5. Move focus through the composer, search and panels while resizing; exactly one first responder, focus never lands in a hidden panel.

## 16 Touch geometry and motion
-

1. Rotate iPhone and iPad during a streaming reply and a keyboard-up composer; nothing sits behind the notch or home indicator and the composer follows the keyboard without a jump.
2. Cross the compact/regular boundary on iPad (simulated container widths 320, 375, 507, 678, full) in both orientations; navigation, panels and Back stay consistent and the selected chat survives.
3. Present and dismiss sheets, fullScreenCover pages and the settings list→page push at Dynamic Type default and the largest accessibility size; no truncation or overlap where DESIGN.md forbids it.
4. Switch appearance, Reduce Motion and Increase Contrast with a sheet open; the sheet keeps position and no flicker is recorded.
5. Show and hide the keyboard across tab switches and panel changes; it closes exactly when the place changes and never leaves a gap.

## Parked: native Hub UI
fixture-hub fixture-hub-account fixture-hub-account-picker fixture-hub-cache fixture-hub-compose fixture-hub-create fixture-hub-mail fixture-hub-mentions fixture-hub-search fixture-hub-signatures fixture-hub-spaces fixture-hub-wechat fixture-hub-tools fixture-hub-media fixture-hub-reactions fixture-hub-reply

The native Hub UI's fate is undecided and the Hub plugin is moving to its own branch. These flows stay as Mac examples and belong to no slice.
