FROM debian@sha256:ab3b3c8c5159eebfca4376430132d53c4d425f869c765ecbe47177a030da575d AS runtime

# Snapshot inputs are immutable. APT still verifies Debian signatures and package hashes.
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && printf '%s\n' \
        'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261212T000000Z/ trixie main' \
        'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261212T000000Z/ trixie-updates main' \
        'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/20261212T000000Z/ trixie-security main' \
        > /etc/apt/sources.list.d/hlatex.list

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        fontconfig lmodern poppler-utils texlive-fonts-recommended \
        texlive-latex-recommended texlive-pictures \
    && rm -rf /var/lib/apt/lists/* \
    && test -f "$(kpsewhich -format=fmt -engine=pdftex pdflatex.fmt)" \
    && mkdir -p /src /out

ENV LC_ALL=C TZ=UTC HOME=/nonexistent TEXMFHOME=/nonexistent XDG_CACHE_HOME=/tmp/hlatex-cache
USER 65534:65534
WORKDIR /src

FROM runtime AS reference

USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends latexmk python3 \
    && rm -rf /var/lib/apt/lists/*
USER 65534:65534
