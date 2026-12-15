#!/bin/sh
set -eu
root=$1
HLATEX_CHECKPOINT_JOBNAME=$2
HLATEX_CHECKPOINT_INPUT=$3
export HLATEX_CHECKPOINT_JOBNAME HLATEX_CHECKPOINT_INPUT
export HLATEX_CHECKPOINT_TITLE=$4
export TMPDIR=/out XDG_CACHE_HOME=/nonexistent
if [ -d /mnt/seed ]; then
    /usr/bin/cp -R /mnt/seed/. /out/
fi
/usr/bin/cp /mnt/prefix.tex /out/hlatex-body.tex
export HLATEX_CHECKPOINT_STREAM=1 HLATEX_CHECKPOINT_NATIVE_RENDER=1 HLATEX_CHECKPOINT_CANCEL=1
export LD_PRELOAD=/opt/checkpoint_gate.so
exec /usr/bin/xelatex -no-pdf -fmt=xelatex -no-shell-escape -interaction=nonstopmode \
    -halt-on-error -file-line-error -recorder -synctex=1 -no-parse-first-line \
    -no-mktex=tex -no-mktex=tfm -no-mktex=pk -output-directory=/out \
    "-jobname=$HLATEX_CHECKPOINT_JOBNAME" "./$root"
