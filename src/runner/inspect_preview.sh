#!/bin/sh
set -eu
pdf=$1
anchor=$2
last_page=$3
map_mode=$4
reuse_page=$5

if [ "$map_mode" != file ]; then
    read -r pdf_size || exit 0
    test "$pdf_size" -gt 0
    test "$pdf_size" -le 16777216
    pdf=/out/candidate.pdf
    /usr/bin/head -c "$pdf_size" > "$pdf"
    test "$(/usr/bin/stat -c '%s' "$pdf")" -eq "$pdf_size"
fi
/usr/bin/timeout -k .2s 5s /usr/bin/pdfinfo -box -f 1 -l "$last_page" "$pdf" > /out/pdfinfo
size=$(/usr/bin/stat -c '%s' /out/pdfinfo)
if [ "$size" -gt 4194304 ]; then
    printf 'HLATEX/1 0\nL pdfinfo\nEND\n'
    exit 0
fi
map_size=0
if [ "$map_mode" = pdf-map ]; then
    if read -r reuse_page; then
        /usr/bin/head -c 33554433 > /out/candidate.synctex.gz
        map_size=$(/usr/bin/stat -c '%s' /out/candidate.synctex.gz)
        test "$map_size" -le 33554432
    fi
fi
raster_size=0
if { [ "$map_mode" = file ] || [ "$map_size" -gt 0 ]; } &&
   /usr/bin/timeout -k .2s 1.5s /bin/sh /mnt/render.sh "$pdf" "$anchor" rgb /out/pdfinfo "$reuse_page" > /out/raster; then
    raster_size=$(/usr/bin/stat -c '%s' /out/raster)
fi

printf 'HLATEX/1 0\nF pdfinfo %s\n' "$size"
/usr/bin/cat /out/pdfinfo
if [ "$raster_size" -gt 0 ] && [ "$raster_size" -le 67108864 ]; then
    printf 'F raster %s\n' "$raster_size"
    /usr/bin/cat /out/raster
fi
printf 'END\n'
