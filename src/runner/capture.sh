#!/bin/sh
set -eu
stem=$1
mode=$2
shift 2
case "$mode" in
    build|preview-seeded|bibtex|biber|makeindex) /usr/bin/cp -R /mnt/seed/. /out/ ;;
esac
case "$mode" in preview|preview-seeded) anchor=$1; shift ;; esac
case "$mode" in bibtex|biber|makeindex) cd /out ;; esac
mkdir /tmp/hlatex

# Preserve only a diagnostic prefix. Keep draining so verbose TeX can exit.
capture() {
    { /usr/bin/head -c 2097153; /usr/bin/cat >/dev/null; } < "$1" > "$2"
}
mkfifo /tmp/hlatex/stdout.pipe /tmp/hlatex/stderr.pipe
capture /tmp/hlatex/stdout.pipe /tmp/hlatex/stdout &
stdout_pid=$!
capture /tmp/hlatex/stderr.pipe /tmp/hlatex/stderr &
stderr_pid=$!
status=0
sample_uptime() {
    read -r uptime _ < /proc/uptime || uptime=unavailable
}
case "$mode" in preview|preview-seeded) sample_uptime; tex_start=$uptime ;; esac
"$@" > /tmp/hlatex/stdout.pipe 2> /tmp/hlatex/stderr.pipe || status=$?
case "$mode" in preview|preview-seeded) sample_uptime; tex_end=$uptime ;; esac
wait "$stdout_pid"
wait "$stderr_pid"

emit() {
    name=$1
    path=$2
    cap=$3
    prefix=$4
    if [ ! -e "$path" ]; then
        return
    fi
    test -f "$path" && test ! -L "$path"
    size=$(/usr/bin/stat -c '%s' -- "$path")
    if [ "$size" -gt "$cap" ]; then
        if [ "$prefix" = yes ]; then
            size=$cap
        else
            printf 'L %s\n' "$name"
            return
        fi
    fi
    printf 'F %s %s\n' "$name" "$size"
    /usr/bin/head -c "$size" -- "$path"
}

if [ "$status" -eq 0 ]; then
    case "$mode" in
        preview|preview-seeded)
            sample_uptime
            render_start=$uptime
            if /bin/sh /mnt/render.sh "/out/$stem.pdf" "$anchor" rgb > /tmp/hlatex/page 2> /tmp/hlatex/page-error; then
                sample_uptime
                printf '%s %s %s %s\n' "$tex_start" "$tex_end" "$render_start" "$uptime" > /tmp/hlatex/timing
                rm -f /tmp/hlatex/page-error
            else
                rm -f /tmp/hlatex/page
            fi
            ;;
    esac
fi

printf 'HLATEX/1 %s\n' "$status"
# A combined preview consumes only the raster and timing on success.
if { [ "$mode" != preview ] && [ "$mode" != preview-seeded ]; } ||
   [ "$status" -ne 0 ] || [ ! -f /tmp/hlatex/page ]; then
    emit stdout /tmp/hlatex/stdout 2097153 yes
    emit stderr /tmp/hlatex/stderr 2097153 yes
    emit log "/out/$stem.log" 2097153 yes
fi
if [ "$status" -eq 0 ]; then
    if [ "$mode" = pass ] || [ "$mode" = build ]; then
        emit pdf "/out/$stem.pdf" 268435456 no
        emit fls "/out/$stem.fls" 8388608 no
        emit synctex "/out/$stem.synctex.gz" 33554432 no
    fi
    case "$mode" in
        build)
            (cd /out && /usr/bin/find . -type f \( -name '*.aux' -o -name '*.toc' -o -name '*.lof' -o -name '*.lot' -o -name '*.out' -o -name '*.bbl' -o -name '*.bcf' -o -name '*.idx' -o -name '*.ind' -o -name '*.run.xml' \) -print0) > /tmp/hlatex/state.paths
            /usr/bin/tar -C /out -cf /tmp/hlatex/state.tar --null --verbatim-files-from -T /tmp/hlatex/state.paths
            emit feedback /tmp/hlatex/state.tar 8388608 no
            ;;
        preview|preview-seeded)
            emit raster /tmp/hlatex/page 67108864 no
            emit raster-error /tmp/hlatex/page-error 4096 yes
            emit timing /tmp/hlatex/timing 96 yes
            ;;
        bibtex|biber)
            emit bbl "/out/$stem.bbl" 8388608 no
            emit blg "/out/$stem.blg" 2097153 yes
            ;;
        makeindex)
            emit ind "/out/$stem.ind" 8388608 no
            emit ilg "/out/$stem.ilg" 2097153 yes
            ;;
    esac
fi
printf 'END\n'
