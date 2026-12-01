# The release image: the static musl binary from dist/ on distroless, as the
# nonroot user. The release workflow builds it after the binaries, so nothing
# compiles here and the image holds the same bytes as the downloads.
FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab
ARG TARGETARCH
# Links the package on ghcr.io to the repository, which gives the repository's
# workflows write access to it.
LABEL org.opencontainers.image.source=https://github.com/OwnHaus/davy
COPY --chmod=0755 dist/image/${TARGETARCH}/davy /davy
# An empty /data owned by nonroot, so a new named volume is writable.
COPY --chown=65532:65532 dist/image/data /data
USER nonroot
VOLUME /data
EXPOSE 8000
# The image has no shell and no curl, so Davy asks its own /healthz, on the
# listen address setup wrote. The start period covers an upgrade's migrations.
HEALTHCHECK --interval=30s --timeout=10s --start-period=2m --retries=3 \
  CMD ["/davy", "healthcheck", "--data", "/data"]
ENTRYPOINT ["/davy"]
