#!/bin/sh
set -eu

capture_feedback() {
    (cd /out && /usr/bin/find . -type f \( -name '*.aux' -o -name '*.toc' -o -name '*.lof' -o -name '*.lot' -o -name '*.out' -o -name '*.bbl' -o -name '*.bcf' -o -name '*.idx' -o -name '*.ind' -o -name '*.run.xml' \) -print0) > /tmp/hlatex/state.paths
    /usr/bin/tar -C /out -cf /tmp/hlatex/state.tar --null --verbatim-files-from -T /tmp/hlatex/state.paths
}

if [ "$#" -eq 1 ] && [ "$1" = archive-feedback ]; then
    capture_feedback
    exit
fi

stem=$1
mode=$2
seed=$3
shift 3
case "$seed" in seed|seed-aux) /usr/bin/cp -R /mnt/seed/. /out/ ;; esac
case "$seed" in
    aux|seed-aux)
        # The controller supplies the complete root .aux on stdin, then closes it.
        /usr/bin/head -c 4097 > "/out/$stem.aux"
        size=$(/usr/bin/stat -c '%s' -- "/out/$stem.aux")
        test "$size" -gt 0 && test "$size" -le 4096 || exit 70
        exec </dev/null
        ;;
esac
case "$mode" in build-preview|opening|preview|preview-seeded) anchor=$1; raster_format=$2; shift 2 ;; esac
inspect_last_page=0
if [ "$mode" = build-preview ]; then inspect_last_page=$1; shift; fi
parallel_inspection=0
if [ "$inspect_last_page" != 0 ]; then
    case "$raster_format" in page-index|rgb-first|rgb-slice:*) parallel_inspection=1 ;; esac
fi
case "$mode" in bibtex|biber|makeindex) cd /out ;; esac
mkdir /tmp/hlatex

# Preserve only a diagnostic prefix. Keep draining so verbose TeX can exit.
capture() {
    { /usr/bin/head -c 2097153; exec /usr/bin/cat >/dev/null; } < "$1" > "$2"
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
case "$mode" in build-preview|opening|preview|preview-seeded) sample_uptime; tex_start=$uptime ;; esac
"$@" > /tmp/hlatex/stdout.pipe 2> /tmp/hlatex/stderr.pipe || status=$?
case "$mode" in build-preview|opening|preview|preview-seeded) sample_uptime; tex_end=$uptime ;; esac

inspect_pdf() {
    /usr/bin/timeout -k .2s 1s /usr/bin/pdfinfo -box -f 1 -l "$inspect_last_page" \
        "/out/$stem.pdf" > /tmp/hlatex/pdfinfo 2>/dev/null || rm -f /tmp/hlatex/pdfinfo
}

render_page() {
    sample_uptime
    render_start=$uptime
    format=$raster_format
    case "$format" in rgb-parallel|rgb-early-feedback) format=rgb ;; esac
    set -- /bin/sh /mnt/render.sh "/out/$stem.pdf" "$anchor" "$format"
    if [ "$inspect_last_page" != 0 ] && [ "$parallel_inspection" = 0 ]; then
        inspect_pdf
        if [ -f /tmp/hlatex/pdfinfo ]; then set -- "$@" /tmp/hlatex/pdfinfo; fi
    fi
    if [ "$mode" = build-preview ] || [ "$mode" = opening ]; then
        # Bound optional rasterization within a verification pass.
        set -- /usr/bin/timeout -k .2s 1s "$@"
    fi
    if "$@" > /tmp/hlatex/page 2> /tmp/hlatex/page-error; then
        sample_uptime
        printf '%s %s %s %s\n' "$tex_start" "$tex_end" "$render_start" "$uptime" > /tmp/hlatex/timing
        rm -f /tmp/hlatex/page-error
    else
        rm -f /tmp/hlatex/page
    fi
}

raster_pid=
inspection_pid=
if [ "$status" -eq 0 ]; then
    case "$mode" in
        build-preview)
            if [ "$parallel_inspection" = 1 ]; then
                inspect_pdf &
                inspection_pid=$!
            fi
            case "$raster_format" in
            rgb-first|rgb-parallel|rgb-early-feedback|rgb-slice:*|page-index)
                # TeX has closed its artifacts. Transport them while the page renders.
                render_page &
                raster_pid=$!
                ;;
            *) render_page ;;
            esac
            ;;
        opening|preview|preview-seeded) render_page ;;
    esac
fi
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
    if [ "$size" -ne 0 ]; then
        /usr/bin/head -c "$size" -- "$path"
    fi
}

emit_group() {
    if [ "$#" -eq 0 ]; then return; fi
    if [ -x /usr/bin/perl ] && [ -r /mnt/emit.pl ]; then
        /usr/bin/perl /mnt/emit.pl "$@"
    else
        while [ "$#" -gt 0 ]; do
            if [ "$1" = auto-feedback ]; then
                capture_feedback
                emit feedback /tmp/hlatex/state.tar "$3" no
            else
                emit "$1" "$2" "$3" "$4"
            fi
            shift 4
        done
    fi
}

printf 'HLATEX/1 %s\n' "$status"
set --
if [ "$status" -eq 0 ]; then
    if [ "${raster_format:-}" = rgb-early-feedback ]; then
        set -- auto-feedback "/out/$stem.aux" 8388608 no
    fi
    case "$mode" in
        pass|build|build-preview) set -- "$@" pdf "/out/$stem.pdf" 268435456 no ;;
        opening) set -- pdf "/out/$stem.pdf" 6291456 no ;;
    esac
fi
# Successful verification reads the TeX log. Terminal diagnostics are needed
# for failures, public pass reports, and bibliography or index errors.
case "$status:$mode" in
    0:build|0:build-preview|0:opening)
        set -- "$@" log "/out/$stem.log" 2097153 yes
        ;;
    0:preview|0:preview-seeded)
        if [ ! -f /tmp/hlatex/page ]; then
            set -- "$@" stdout /tmp/hlatex/stdout 2097153 yes \
                stderr /tmp/hlatex/stderr 2097153 yes log "/out/$stem.log" 2097153 yes
        fi
        ;;
    *)
        set -- "$@" stdout /tmp/hlatex/stdout 2097153 yes \
            stderr /tmp/hlatex/stderr 2097153 yes log "/out/$stem.log" 2097153 yes
        ;;
esac
if [ "$status" -eq 0 ]; then
    case "$mode" in
        pass|build|build-preview)
            set -- "$@" fls "/out/$stem.fls" 8388608 no synctex "/out/$stem.synctex.gz" 33554432 no
            ;;
        opening)
            # Keep the raster even when full artifacts are too large to reuse.
            set -- "$@" fls "/out/$stem.fls" 2097152 no synctex "/out/$stem.synctex.gz" 2097152 no
            ;;
    esac
fi
if [ "$status" -eq 0 ] && [ "${raster_format:-}" != rgb-early-feedback ]; then
    case "$mode" in
        build|build-preview) set -- "$@" auto-feedback "/out/$stem.aux" 8388608 no ;;
        opening) set -- "$@" auto-feedback "/out/$stem.aux" 2097152 no ;;
    esac
fi
emit_group "$@"
set --
if [ "$status" -eq 0 ]; then
    case "$mode" in
        bibtex|biber)
            emit bbl "/out/$stem.bbl" 8388608 no
            emit blg "/out/$stem.blg" 2097153 yes
            ;;
        makeindex)
            emit ind "/out/$stem.ind" 8388608 no
            emit ilg "/out/$stem.ilg" 2097153 yes
            ;;
    esac
    case "$mode" in build-preview|opening|preview|preview-seeded)
        if [ -n "$raster_pid" ]; then wait "$raster_pid"; fi
        if [ -n "$inspection_pid" ]; then wait "$inspection_pid"; fi
        if [ "$inspect_last_page" != 0 ]; then
            set -- "$@" pdfinfo /tmp/hlatex/pdfinfo 4194304 no
        fi
            set -- "$@" raster /tmp/hlatex/page 67108864 no \
                raster-error /tmp/hlatex/page-error 4096 yes timing /tmp/hlatex/timing 96 yes
    esac
fi
emit_group "$@"
printf 'END\n'
