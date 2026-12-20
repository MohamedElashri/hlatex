#!/bin/sh
set -eu
support=/usr/libexec/hlatex/texyon-support
export XDG_CACHE_HOME=/out/texyon-cache
export LD_LIBRARY_PATH="$support/lib"
/usr/bin/mkdir "$XDG_CACHE_HOME"
/usr/bin/cp -R "$support/cache/." "$XDG_CACHE_HOME/"
exec "$support/engine" preview --protocol 3 --only-cached --ladder-mib 192 --pack "${1:-$support/pack}"
