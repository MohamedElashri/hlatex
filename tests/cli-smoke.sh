#!/usr/bin/env bash
set -euo pipefail

hlatex=$(realpath "${1:?pass the path to hlatex}")
: "${HLATEX_RUNTIME_ARCHIVE:?set the pinned runtime path}"
: "${HLATEX_RUNSC:?set the pinned gVisor executable path}"

work=$(mktemp -d)
service=
cleanup() {
    if [[ -n $service ]]; then
        kill "$service" 2>/dev/null || true
        wait "$service" || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

mkdir "$work/project"
cat >"$work/project/main.tex" <<'TEX'
\documentclass{article}
\begin{document}
The page contains \(x^2\).
\end{document}
TEX
"$hlatex" build "$work/project/main.tex" --output "$work/main.pdf"
test "$(head -c 5 "$work/main.pdf")" = '%PDF-'

"$hlatex" serve --state-dir "$work/service" >"$work/service.log" 2>&1 &
service=$!
for _ in {1..300}; do
    [[ -S $work/service/service.sock ]] && break
    if ! kill -0 "$service" 2>/dev/null; then
        cat "$work/service.log" >&2
        exit 1
    fi
    sleep 0.1
done
"$hlatex" preview "$work/project/main.tex" --socket "$work/service/service.sock" \
    --project smoke --focus main.tex:3 --output "$work/preview.png"
test "$(od -An -tx1 -N8 "$work/preview.png" | tr -d ' \n')" = 89504e470d0a1a0a
