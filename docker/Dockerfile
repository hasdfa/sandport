# Supply a release directory containing both Linux archives and SHA256SUMS.
FROM --platform=$BUILDPLATFORM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f AS unpack
ARG TARGETARCH
ARG VERSION
RUN --mount=from=release,target=/release,ro \
    set -eu; cd /release; \
    case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; *) exit 1 ;; esac; \
    archive="sandport-v${VERSION}-$arch-unknown-linux-musl.tar.gz"; \
    awk -v file="$archive" '$2 == file { print }' SHA256SUMS | sha256sum -c -; \
    mkdir /out; tar -xzf "$archive" -C /out sandport LICENSE THIRD-PARTY-NOTICES.txt

FROM docker:29.10.2-cli@sha256:cc8dfc3346c62e18fef4a763004e6a4a09edbe23c2796b5a531bc416fea27439
ARG VERSION
ARG REVISION
LABEL org.opencontainers.image.title="Sandport" \
      org.opencontainers.image.description="Self-hosted Linux sandbox server for Kortix with a Platinum-compatible API subset" \
      org.opencontainers.image.source="https://github.com/hasdfa/sandport" \
      org.opencontainers.image.documentation="https://hasdfa.github.io/sandport/#container" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="$VERSION" \
      org.opencontainers.image.revision="$REVISION"
COPY --from=unpack /out/sandport /usr/local/bin/sandport
COPY --from=unpack /out/LICENSE /out/THIRD-PARTY-NOTICES.txt /usr/share/doc/sandport/
COPY --chmod=755 entrypoint.sh /usr/local/bin/sandport-entrypoint
ENV HOME=/tmp
WORKDIR /var/lib/sandport
ENTRYPOINT ["/usr/local/bin/sandport-entrypoint"]
CMD ["serve"]
