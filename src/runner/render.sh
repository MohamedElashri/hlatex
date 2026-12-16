#!/bin/sh
# Controller-owned. Receives the PDF path, a validated SyncTeX anchor or empty,
# and an optional request for bounded RGB rather than PNG.
set -eu
pdf=$1
anchor=$2
format=${3:-png}
if [ "$anchor" = "text" ]; then
    exec /usr/bin/pdftotext -bbox -enc UTF-8 "$pdf" -
fi
if [ "${anchor#edit:}" != "$anchor" ]; then
    exec /usr/bin/synctex edit -o "${anchor#edit:}:$pdf"
fi
render_tmp=$(/usr/bin/mktemp -d /tmp/hlatex-raster.XXXXXXXX)
if [ -z "$anchor" ] && [ "$format" = rgb ] &&
   [ -x /usr/libexec/hlatex/first-raster ] &&
   /usr/libexec/hlatex/first-raster "$pdf" >"$render_tmp/first"
then
    exec /usr/bin/cat "$render_tmp/first"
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
/usr/bin/pdfinfo -f "$page" -l "$page" "$pdf" > "$render_tmp/geometry"
pixels=$(/usr/bin/awk -v page="$page" '
    $1 == "Page" && $2 == page && $3 == "size:" {
        if ($4 !~ /^[0-9]+([.][0-9]+)?$/ || $6 !~ /^[0-9]+([.][0-9]+)?$/ || $4 <= 0 || $6 <= 0) exit 1
        w = $4 * 4 / 3; h = $6 * 4 / 3
        pixels = (int(w) + (w != int(w))) * (int(h) + (h != int(h)))
        if (pixels > 16000000) exit 1
        seen++
    }
    END {if (seen != 1) exit 1; printf "%.0f\n", pixels}
' "$render_tmp/geometry") || { echo 'Invalid or oversized page geometry' >&2; exit 1; }
/usr/bin/rm -r "$render_tmp"
printf '%s\n' "$page"
# Keep the worst-case RGB payload under 9 MB for the combined runner's tmpfs.
if [ "$format" = rgb ] && [ "$pixels" -le 3000000 ]; then
    exec /usr/bin/pdftoppm -f "$page" -l "$page" -r 96 -singlefile "$pdf"
fi
exec /usr/bin/pdftoppm -f "$page" -l "$page" -r 96 -png -singlefile "$pdf"
