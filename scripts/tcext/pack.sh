#!/usr/bin/env bash
# Assembles and validates the Tinycast extension bundle for switchyard:
#
#   <out>/switchyard.tcext/
#     Contents/MacOS/switchyard        the rust binary (chmod +x mandatory)
#     Contents/Resources/extension.json  from scripts/tcext/extension.json,
#                                       with @VERSION@ substituted
#     Contents/Resources/assets/*.png    the icons from extension/assets/
#     Contents/Resources/assets/*.txt    the Open WebUI license materials:
#                                        clause 2 of the Open WebUI License
#                                        requires binary redistributions of the
#                                        logo assets to reproduce the copyright
#                                        notice, conditions and disclaimer
#
# The pack tool itself is private, so the manifest is hand-crafted and only
# checked here: it must parse, its id must equal the bundle's directory name
# (switchyard.tcext -> "switchyard") and the binary must carry the exec bit.
#
# Usage: scripts/tcext/pack.sh --version X.Y.Z --binary <path> --out <dir>
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TEMPLATE="$ROOT/scripts/tcext/extension.json"
ASSETS="$ROOT/extension/assets"

VERSION="" BINARY="" OUT=""
usage() { echo "usage: pack.sh --version X.Y.Z --binary <path> --out <dir>" >&2; exit 1; }
while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="${2:-}"; shift 2 ;;
    --binary)  BINARY="${2:-}";  shift 2 ;;
    --out)     OUT="${2:-}";     shift 2 ;;
    *) usage ;;
  esac
done
[ -n "$VERSION" ] && [ -n "$BINARY" ] && [ -n "$OUT" ] || usage

# git tags carry a leading v ("v0.3.3"); the manifest wants bare semver.
VERSION="${VERSION#v}"
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "not semver: $VERSION" >&2; exit 1; }

[ -f "$BINARY" ] && [ -x "$BINARY" ] || { echo "no such executable: $BINARY" >&2; exit 1; }
[ -f "$TEMPLATE" ] || { echo "no manifest template: $TEMPLATE" >&2; exit 1; }
for n in ICON-NOTICE.txt OPEN-WEBUI-LICENSE.txt; do
  [ -f "$ASSETS/$n" ] || { echo "missing license material $ASSETS/$n (Open WebUI License clause 2 requires shipping it with the binary redistribution)" >&2; exit 1; }
done

BUNDLE="$OUT/switchyard.tcext"
rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources/assets"

cp "$BINARY" "$BUNDLE/Contents/MacOS/switchyard"
chmod +x "$BUNDLE/Contents/MacOS/switchyard"

sed "s/@VERSION@/$VERSION/" "$TEMPLATE" > "$BUNDLE/Contents/Resources/extension.json"
MANIFEST="$BUNDLE/Contents/Resources/extension.json"

cp "$ASSETS/icon.png" "$BUNDLE/Contents/Resources/assets/"
for f in "$ASSETS"/menubar*.png; do
  [ -e "$f" ] && cp "$f" "$BUNDLE/Contents/Resources/assets/"
done
# Open WebUI License clause 2: binary redistributions of the logo assets must
# ship the copyright notice + license conditions + disclaimer alongside them.
cp "$ASSETS/ICON-NOTICE.txt" "$ASSETS/OPEN-WEBUI-LICENSE.txt" "$BUNDLE/Contents/Resources/assets/"

# -- validate ---------------------------------------------------------------
python3 -m json.tool "$MANIFEST" > /dev/null || { echo "manifest is not valid JSON" >&2; exit 1; }
! grep -q '@VERSION@' "$MANIFEST" || { echo "sed did not substitute @VERSION@" >&2; exit 1; }
[ -x "$BUNDLE/Contents/MacOS/switchyard" ] || { echo "binary lost its exec bit" >&2; exit 1; }

ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["id"])' "$MANIFEST")
DIRNAME=$(basename "$BUNDLE" .tcext)
[ "$ID" = "$DIRNAME" ] || { echo "manifest id '$ID' != bundle dir '$DIRNAME'" >&2; exit 1; }

# Cross-field rules the Tinycast host enforces while decoding the bundle: a
# violation makes it skip the WHOLE extension at load, so fail here instead.
#   - widget, when present, must be {"interval": "<n>smhd"} (>= 10s) on a
#     view-mode command with no top-level interval and no required argument
#     lacking a default; `true` does not decode (the release blocker).
#   - interval is forbidden on view-mode commands (the host polls widgets).
#   - every interval: "<n><unit>", n >= 1, no leading zeros, >= 10s total.
python3 - "$MANIFEST" <<'PY' || exit 1
import json, re, sys

manifest = json.load(open(sys.argv[1]))
INTERVAL = re.compile(r"^([1-9][0-9]*)([smhd])$")
UNIT_SEC = {"s": 1, "m": 60, "h": 3600, "d": 86400}

def die(msg):
    print(msg, file=sys.stderr)
    sys.exit(1)

def check_interval(what, value):
    if not isinstance(value, str):
        die(f"{what}: interval must be a string, got {value!r}")
    m = INTERVAL.match(value)
    if not m:
        die(f"{what}: interval '{value}' must be [1-9][0-9]* followed by s/m/h/d (no leading zeros)")
    if int(m.group(1)) * UNIT_SEC[m.group(2)] < 10:
        die(f"{what}: interval '{value}' is below the 10s minimum")

for cmd in manifest.get("commands", []):
    name = f"command {cmd.get('name', '<unnamed>')}"
    mode = cmd.get("mode")
    widget = cmd.get("widget")  # absent or null: not a widget command
    interval = cmd.get("interval")

    if interval is not None:
        check_interval(name, interval)
    if mode == "view" and interval is not None:
        die(f"{name}: view-mode commands must not carry an interval")

    if widget is None:
        continue
    if not isinstance(widget, dict):
        die(f"{name}: widget must be an object like {{\"interval\": \"30s\"}} or be absent, got {widget!r}")
    if set(widget) != {"interval"}:
        die(f"{name}: widget object may only carry 'interval', got {sorted(widget)}")
    check_interval(f"{name} widget", widget["interval"])
    if mode != "view":
        die(f"{name}: widget commands must use mode 'view', got {mode!r}")
    if interval is not None:
        die(f"{name}: widget commands must not carry a top-level interval")
    for arg in cmd.get("arguments", []):
        if arg.get("required") and "default" not in arg:
            die(f"{name}: required argument '{arg.get('name', '<unnamed>')}' lacks a default (widget runs are unattended)")
PY

echo "packed $BUNDLE ($ID $VERSION):"
find "$BUNDLE" | sort
