#!/bin/sh
# Experimental rendering after a body-prefix checkpoint. The page reported to
# the controller is the original XDV page, before one-page PDF conversion.
set -eu
anchor=$1
hint=${2:-0}
xdv=/out/${3:-main}.xdv
pdf=/out/hlatex-one-page.pdf
speculative=
cancel_guess() {
    if [ -n "$speculative" ]; then
        kill "$speculative" 2>/dev/null || true
        wait "$speculative" 2>/dev/null || true
    fi
}
trap cancel_guess EXIT
read -r start _ < /proc/uptime
if [ "$hint" -gt 0 ]; then
    /usr/bin/xdvipdfmx -q -E -z 1 -s "$hint" -o /out/hlatex-guess.pdf "$xdv" &
    speculative=$!
fi
/usr/bin/synctex view -i "$anchor" -o "$xdv" > /out/hlatex-map
page=$(/usr/bin/awk '
    /^Page:/ {
        sub(/^Page:[[:space:]]*/, "")
        if (NF != 1 || $1 !~ /^[0-9]+$/ || $1 < 1 || $1 > 10000) exit 1
        if (found && found != $1) exit 1
        found = $1
    }
    END {if (!found) exit 1; print found}
' /out/hlatex-map)
read -r mapped _ < /proc/uptime
hit=0
if [ "$hint" -gt 0 ] && [ "$page" -eq "$hint" ] && wait "$speculative"; then
    hit=1
    pdf=/out/hlatex-guess.pdf
else
    cancel_guess
    /usr/bin/xdvipdfmx -q -E -z 1 -s "$page" -o "$pdf" "$xdv"
fi
speculative=
read -r converted _ < /proc/uptime
printf 'HLATEX XDV %s %s %s %s\n' "$start" "$mapped" "$converted" "$hit" >&2
if [ "${HLATEX_CHECKPOINT_BOUNDED_RASTER:-}" = 1 ]; then
    printf '%s\n' "$page"
    set -- /usr/bin/pdftoppm -f 1 -l 1 -r "${HLATEX_CHECKPOINT_DPI:-96}" -x 0 -y 0 -W 4096 -H 4096 -singlefile
    if [ "${HLATEX_CHECKPOINT_RAW_RASTER:-}" != 1 ]; then set -- "$@" -png; fi
    exec "$@" "$pdf"
fi
# Replace only the header. The renderer still validates the selected page geometry.
/bin/sh /mnt/render.sh "$pdf" page:1 | {
    read -r first
    test "$first" = 1
    printf '%s\n' "$page"
    exec /usr/bin/cat
}
