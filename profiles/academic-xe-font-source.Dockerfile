FROM hlatex-extended-runtime:20261212 AS runtime
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        fonts-texgyre fonts-texgyre-math texlive-science texlive-fonts-extra \
    && rm -rf /var/lib/apt/lists/* \
    && test -f "$(kpsewhich siunitx.sty)" \
    && test -f "$(kpsewhich GoudyIn.sty)" \
    && fc-cache -f \
    && fc-list : family | grep -Fx 'TeX Gyre Pagella'
USER 65534:65534

FROM runtime AS reference
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends latexmk \
    && rm -rf /var/lib/apt/lists/*
USER 65534:65534
