# shellcheck shell=sh
# The desktop driver Computer Use runs inside Polymux Server.app, so the grants the user gives the server
# are the ones it uses. MIT licensed; pinned by version and checksum. Usage: fetch_cua_driver
# Sets CUA_DRIVER to the verified binary, cached under .build/cua-driver.
CUA_DRIVER_VERSION=0.62.1
CUA_DRIVER_SHA256=05ed121a1c57c83c8af22914e93ea02b1795e5d971b6761deaf6d6edb951f5f8

fetch_cua_driver() {
  dir="$ROOT/.build/cua-driver/$CUA_DRIVER_VERSION"
  if [ ! -x "$dir/cua-driver" ]; then
    archive="cua-driver-rs-$CUA_DRIVER_VERSION-darwin-universal-binary.tar.gz"
    work=$(mktemp -d) || return 1
    curl -fsSL -o "$work/$archive" \
      "https://github.com/trycua/cua/releases/download/cua-driver-rs-v$CUA_DRIVER_VERSION/$archive" || { rm -rf "$work"; return 1; }
    [ "$(shasum -a 256 "$work/$archive" | cut -d' ' -f1)" = "$CUA_DRIVER_SHA256" ] || {
      echo "cua-driver $CUA_DRIVER_VERSION does not match its pinned checksum." >&2; rm -rf "$work"; return 1
    }
    mkdir -p "$dir" && tar -xzf "$work/$archive" -C "$work" cua-driver && mv "$work/cua-driver" "$dir/cua-driver" || { rm -rf "$work"; return 1; }
    rm -rf "$work"
  fi
  CUA_DRIVER="$dir/cua-driver"
}
