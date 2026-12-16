#!/bin/sh
set -eu
native=/usr/libexec/hlatex/first-raster
if [ -x "$native" ] && "$native" --supports-pages 2>/dev/null; then
    exec "$native" /src/main.pdf --pages
fi
output=/tmp/hlatex-page
while IFS= read -r page; do
    case "$page" in
        ''|*[!0-9]*) exit 2 ;;
    esac
    if /bin/sh /mnt/render.sh /src/main.pdf "page:$page" rgb >"$output"; then
        printf '%012d' "$(/usr/bin/wc -c <"$output")"
        /usr/bin/cat "$output"
    else
        printf '%012d' 0
    fi
done
