#!/bin/bash
# Measures what the app costs in everyday situations: see main.dart.
#
#   tool/battery/run.sh BUNDLE        (from: flutter build linux --profile -t tool/battery/main.dart)
#
# Environment: BATTERY_SERVER, BATTERY_USER, BATTERY_PASSWORD (a Jellyfin with some music on it),
# BATTERY_SECONDS (for each situation, 8). Needs Xvfb. Nothing is played aloud, and everything the
# app keeps goes to a folder of its own. Run it on an otherwise idle machine.
set -e
bundle=$(readlink -f "$1")
home=$(mktemp -d /tmp/finamp-battery-XXXXXX)
mkdir -p "$home/run" && chmod 700 "$home/run"
export HOME=$home XDG_RUNTIME_DIR=$home/run XDG_CACHE_HOME=$home/cache XDG_CONFIG_HOME=$home/config XDG_DATA_HOME=$home/data
export RUSTYAMP_OUTPUT=null GDK_BACKEND=x11 LIBGL_ALWAYS_SOFTWARE=1 NO_AT_BRIDGE=1
unset WAYLAND_DISPLAY PULSE_SERVER
cd "$home"
exec dbus-run-session -- xvfb-run -a -s "-screen 0 1280x800x24" "$bundle/finamp"
