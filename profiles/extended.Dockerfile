ARG PDF_RUNTIME=hlatex-pdf-runtime:20261212
FROM ${PDF_RUNTIME} AS runtime
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        biber texlive-bibtex-extra texlive-xetex texlive-luatex texlive-lang-arabic \
    && rm -rf /var/lib/apt/lists/* \
    && test -f "$(kpsewhich -format=fmt -engine=xetex xelatex.fmt)" \
    && test -f "$(kpsewhich -format=fmt -engine=luahbtex lualatex.fmt)" \
    && fc-cache -f
USER 65534:65534

FROM runtime AS reference
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends latexmk \
    && rm -rf /var/lib/apt/lists/*
USER 65534:65534
