ARG EXTENDED_RUNTIME=hlatex-extended-runtime:20261212
ARG FONTS_EXTRA_SOURCE=hlatex-academic-xe-runtime:20261212
# The source stage uses the same signed Debian snapshot as the parent runtime.
FROM ${FONTS_EXTRA_SOURCE} AS initials
FROM ${EXTENDED_RUNTIME} AS runtime
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        fonts-texgyre fonts-texgyre-math texlive-science \
    && rm -rf /var/lib/apt/lists/*
# Include Goudy Initialen and its license without the full optional font collection.
COPY --from=initials /usr/share/texlive/texmf-dist/tex/latex/cfr-initials/GoudyIn.sty /usr/share/texlive/texmf-dist/tex/latex/cfr-initials/GoudyIn.sty
COPY --from=initials /usr/share/texlive/texmf-dist/tex/latex/initials/GoudyIn.fd /usr/share/texlive/texmf-dist/tex/latex/initials/GoudyIn.fd
COPY --from=initials /usr/share/texlive/texmf-dist/fonts/map/dvips/initials/GoudyIn.map /usr/share/texlive/texmf-dist/fonts/map/dvips/initials/GoudyIn.map
COPY --from=initials /usr/share/texlive/texmf-dist/fonts/type1/public/initials/GoudyIn.pfb /usr/share/texlive/texmf-dist/fonts/type1/public/initials/GoudyIn.pfb
COPY --from=initials /usr/share/texlive/texmf-dist/fonts/tfm/public/initials/GoudyIn.tfm /usr/share/texlive/texmf-dist/fonts/tfm/public/initials/GoudyIn.tfm
COPY --from=initials /usr/share/texlive/texmf-dist/fonts/afm/public/initials/GoudyIn.afm /usr/share/texlive/texmf-dist/fonts/afm/public/initials/GoudyIn.afm
COPY --from=initials /usr/share/doc/texlive-fonts-extra/copyright /usr/share/doc/hlatex-goudy/texlive-fonts-extra.copyright
RUN mktexlsr \
    && updmap-sys --enable Map=GoudyIn.map \
    && test -f "$(kpsewhich siunitx.sty)" \
    && test -f "$(kpsewhich GoudyIn.sty)" \
    && find /usr/share/fonts /usr/share/texmf/fonts /usr/share/texlive/texmf-dist/fonts -type d -exec touch -d @1735689600 {} + \
    && fc-cache -f \
    && fc-list : family | grep -Fx 'TeX Gyre Pagella'
USER 65534:65534

FROM runtime AS reference
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends latexmk \
    && rm -rf /var/lib/apt/lists/*
USER 65534:65534
