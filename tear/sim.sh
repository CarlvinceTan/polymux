#!/bin/sh
# A throwaway simulator for the touch model. Never touches an existing device.
#   tear/sim.sh create <device type id> <runtime id>   prints the new UDID (booted, headless)
#   tear/sim.sh install <udid> <Polymux.app>          installs it as com.flarehq.polymux.app.test.tear
#   tear/sim.sh delete <udid>                          shuts down and deletes that device
set -eu
case ${1:-} in
  create)
    udid=$(xcrun simctl create "Tear $$" "$2" "$3")
    xcrun simctl boot "$udid"
    xcrun simctl bootstatus "$udid" -b >/dev/null
    # SwiftUI builds its accessibility elements, which the frame sampler reads, only with this on.
    xcrun simctl spawn "$udid" defaults write com.apple.Accessibility ApplicationAccessibilityEnabled -bool true
    echo "$udid" ;;
  install)
    work=$(mktemp -d "${TMPDIR:-/tmp}/tear-sim.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    ditto "$3" "$work/Tear.app"
    python3 - "$work/Tear.app" <<'PY'
import pathlib, plistlib, sys
bundle = pathlib.Path(sys.argv[1])
new = "com.flarehq.polymux.app.test.tear"
plist = bundle / "Info.plist"
values = plistlib.loads(plist.read_bytes())
original = values["CFBundleIdentifier"]
values.update(CFBundleIdentifier=new, CFBundleName="Polymux Tear", CFBundleDisplayName="Polymux Tear")
plist.write_bytes(plistlib.dumps(values))
# simctl refuses an extension whose identifier isn't under its app's.
for extension in bundle.glob("PlugIns/*.appex/Info.plist"):
    nested = plistlib.loads(extension.read_bytes())
    nested["CFBundleIdentifier"] = new + nested["CFBundleIdentifier"].removeprefix(original)
    extension.write_bytes(plistlib.dumps(nested))
PY
    xcrun simctl install "$2" "$work/Tear.app" ;;
  delete)
    xcrun simctl shutdown "$2" 2>/dev/null || true
    xcrun simctl delete "$2" ;;
  *) echo "usage: $0 create <type> <runtime> | install <udid> <app> | delete <udid>" >&2; exit 2 ;;
esac
