# iPhone Mirroring

Use it only if the instructions say the user has authorised it; then don't ask
first, including carrying on with sign-ups, app approvals and in-app codes on
the phone. With "Authenticate automatically" set in the app and this Mac
enabled on the phone, there is no Touch ID or Mac password prompt.

Use Cua's `launch_app` with `bundle_id` `com.apple.ScreenContinuity` to open it
without taking focus. The window ("iPhone Mirroring") is one image of the phone
screen: no accessibility tree, so use window-scoped screenshots and pixel actions,
and re-shoot after every step. It connects only while the iPhone is locked and
nearby; if it shows "iPhone in Use", the user is on the phone, so use another
source or ask them. If the phone asks for its passcode, the instructions name
the vault entry. Quit the app when done (`osascript -e 'tell application
"iPhone Mirroring" to quit'`).

If it shows "Timed Out" after "Connecting to iPhone…", the Mac sees the phone
over Bluetooth but can't reach it over Wi-Fi: the phone must be on the same
Wi-Fi as the Mac with Wi-Fi and Bluetooth on (`dns-sd -B _companion-link._tcp`
lists the phone when it is). Networks with client isolation (guest, hotel,
campus Wi-Fi; the log shows "DNS resolution stall") block it outright; retrying
won't help.

Fix for isolated Wi-Fi: switch the Mac to the iPhone's Personal Hotspot
yourself, silently, then switch back when done. The instructions name the
hotspot, its vault entry and the user's usual network:

```sh
wifi-join "<hotspot name>"   # password from vault "iPhone hotspot" (or $WIFI_JOIN_VAULT_ENTRY)
wifi-join "<usual network>"  # back; password from the System keychain via vsudo
```

Mirroring works over the hotspot (iOS 18.2+). The phone must be broadcasting
it (Settings > Personal Hotspot > Allow Others to Join); if `wifi-join` says
"not found", ask the user to turn that on. Use `wifi-join`, not `networksetup
-setairportnetwork` or a CoreWLAN binary: only Apple's own code may join a
network, so those fail with -3900 even as root. `ipconfig getifaddr en0` shows
where you are (172.20.10.x = hotspot); macOS can drift back to a known Wi-Fi,
so re-check before each session. The app's own log: `/usr/bin/log show --last
5m --info --predicate 'processID == PID'` (plain `log` is a zsh builtin).
