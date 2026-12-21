# syntax=docker/dockerfile:1
#
# danfoss-link-bridge as a container image: a static (musl) binary in an empty image.
#
#   podman build -f Containerfile -t danfoss-link-bridge .                  # the bridge (default)
#   podman build -f Containerfile --target addon -t danfoss-link-bridge-addon .  # the add-on
#
# The build stage runs on the build machine's platform and cross-compiles for the target platform
# (amd64 or arm64), linking with rust-lld; the final stages only copy files.

ARG RUST_VERSION=1
ARG TARGETARCH

FROM --platform=$BUILDPLATFORM docker.io/library/rust:${RUST_VERSION}-slim AS build
ARG TARGETARCH
WORKDIR /src
RUN case "$TARGETARCH" in \
        amd64) echo x86_64-unknown-linux-musl ;; \
        arm64) echo aarch64-unknown-linux-musl ;; \
        *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac > /rust-target \
    && rustup target add "$(cat /rust-target)" \
    && mkdir -p /rootfs/data
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_TERM_COLOR=never
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    target="$(cat /rust-target)" \
    && cargo build --locked --release -p danfoss-link-bridge --target "$target" \
    && cp "target/$target/release/danfoss-link-bridge" /rootfs/danfoss-link-bridge

# The add-on image: the root user, the `io.hass.*` labels (`io.hass.arch` in Home Assistant's
# names for the platforms) and `addon` as the command.
FROM scratch AS addon-amd64
LABEL io.hass.arch="amd64"

FROM scratch AS addon-arm64
LABEL io.hass.arch="aarch64"

FROM addon-${TARGETARCH} AS addon
ARG VERSION=0.0.0-dev
COPY --from=build /rootfs/danfoss-link-bridge /danfoss-link-bridge
LABEL io.hass.type="app" \
      io.hass.version="${VERSION}" \
      org.opencontainers.image.title="danfoss-link-bridge-addon" \
      org.opencontainers.image.description="The Home Assistant add-on of danfoss-link-bridge" \
      org.opencontainers.image.source="https://github.com/Jacob-Steentoft/danfoss-link" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}"
ENTRYPOINT ["/danfoss-link-bridge"]
CMD ["addon"]

# The bridge on its own (the default target): user 65532, and /data owned by that user.
FROM scratch AS bridge
ARG VERSION=0.0.0-dev
COPY --from=build /rootfs/danfoss-link-bridge /danfoss-link-bridge
COPY --from=build --chown=65532:65532 /rootfs/data /data
ENV DANFOSS_CREDENTIALS_FILE=/data/credentials.json
USER 65532:65532
LABEL org.opencontainers.image.title="danfoss-link-bridge" \
      org.opencontainers.image.description="A Danfoss Link CC heating controller in Home Assistant, over MQTT" \
      org.opencontainers.image.source="https://github.com/Jacob-Steentoft/danfoss-link" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}"
ENTRYPOINT ["/danfoss-link-bridge"]
CMD ["run"]
