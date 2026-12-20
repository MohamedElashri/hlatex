#!/bin/sh
# Controller-owned. Receives the PDF path, a validated SyncTeX anchor or empty,
# an optional raster format, PDF geometry, and a page whose raster already exists.
set -eu
pdf=$1
anchor=$2
format=${3:-png}
geometry=${4:-}
reuse_page=${5:-0}
if [ "$anchor" = "text" ]; then
    exec /usr/bin/pdftotext -bbox -enc UTF-8 "$pdf" -
fi
if [ "${anchor#edit:}" != "$anchor" ]; then
    exec /usr/bin/synctex edit -o "${anchor#edit:}:$pdf"
fi
render_tmp=$(/usr/bin/mktemp -d /tmp/hlatex-raster.XXXXXXXX)
first_renderer=/usr/libexec/hlatex/first-raster
first_pid=
cancel_first() {
    if [ -n "$first_pid" ]; then
        kill "$first_pid" 2>/dev/null || true
        wait "$first_pid" || true
        first_pid=
    fi
}
if [ "$format" = rgb-first ]; then
    format=rgb
    if [ -x "$first_renderer" ]; then
        # A previous one-page revision makes this a good guess. SyncTeX still
        # selects the page before any raster is returned.
        "$first_renderer" "$pdf" > "$render_tmp/first" 2>/dev/null &
        first_pid=$!
        trap cancel_first 0
    fi
fi
page=1
if [ "${anchor#page:}" != "$anchor" ]; then
    page=${anchor#page:}
elif [ -n "$anchor" ]; then
    /usr/bin/synctex view -i "$anchor" -o "$pdf" > "$render_tmp/map"
    page=$(/usr/bin/awk '
        /^Page:/ {
            sub(/^Page:[[:space:]]*/, "")
            if (NF != 1 || $1 !~ /^[0-9]+$/ || ($1 + 0) < 1 || ($1 + 0) > 10000) exit 1
            if (page && page != ($1 + 0)) exit 1
            page = $1 + 0
        }
        END {if (!page) exit 1; print page}
    ' "$render_tmp/map") || { echo 'No unique SyncTeX page' >&2; exit 1; }
fi
if [ "$page" = "$reuse_page" ]; then
    printf '%s\n' "$page"
    exit 0
fi
if [ -n "$first_pid" ]; then
    if [ "$page" = 1 ]; then
        if wait "$first_pid"; then
            first_pid=
            exec /usr/bin/cat "$render_tmp/first"
        fi
        first_pid=
    else
        cancel_first
    fi
elif [ "$page" = 1 ] && [ "${anchor#page:}" = "$anchor" ] && [ "$format" = rgb ] &&
     [ -x "$first_renderer" ] && "$first_renderer" "$pdf" > "$render_tmp/first"
then
    exec /usr/bin/cat "$render_tmp/first"
fi
case "$format" in
    page-index) printf '%s\n' "$page"; exit 0 ;;
    rgb-slice:*)
        # Bound Poppler's bitmap before rendering. The controller discards
        # any raster touching this boundary and renders the whole page anew.
        printf '%s\n' "$page"
        exec /usr/bin/pdftoppm -f "$page" -l "$page" -r 96 -sz "${format#rgb-slice:}" -singlefile "$pdf"
        ;;
esac
if [ -z "$geometry" ]; then
    geometry=$render_tmp/geometry
    /usr/bin/pdfinfo -f "$page" -l "$page" "$pdf" > "$geometry"
fi
pixels=$(/usr/bin/awk -v page="$page" '
    $1 == "Page" && $2 == page && $3 == "size:" {
        if ($4 !~ /^[0-9]+([.][0-9]+)?$/ || $6 !~ /^[0-9]+([.][0-9]+)?$/ || $4 <= 0 || $6 <= 0) exit 1
        w = $4 * 4 / 3; h = $6 * 4 / 3
        pixels = (int(w) + (w != int(w))) * (int(h) + (h != int(h)))
        if (pixels > 16000000) exit 1
        seen++
    }
    END {if (seen != 1) exit 1; printf "%.0f\n", pixels}
' "$geometry") || { echo 'Invalid or oversized page geometry' >&2; exit 1; }
/usr/bin/rm -r "$render_tmp"
printf '%s\n' "$page"
# Keep the worst-case RGB payload under 9 MB for the combined runner's tmpfs.
if [ "$format" = rgb ] && [ "$pixels" -le 3000000 ]; then
    exec /usr/bin/pdftoppm -f "$page" -l "$page" -r 96 -singlefile "$pdf"
fi
exec /usr/bin/pdftoppm -f "$page" -l "$page" -r 96 -png -singlefile "$pdf"
