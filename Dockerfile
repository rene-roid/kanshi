# Build stage. It always runs on the build machine's own architecture and
# cross-compiles for the target, so a multi-arch image builds at full speed
# with no QEMU emulation. Nothing here has any C in it, so the linker that
# comes with Rust is the only tool another architecture takes.
FROM --platform=$BUILDPLATFORM rust:1-alpine AS build

ARG TARGETARCH

WORKDIR /src
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      *) echo "no build for $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    if [ "$arch" != "$(uname -m)" ]; then \
      printf '[target.%s-unknown-linux-musl]\nlinker = "rust-lld"\n' "$arch" > /usr/local/cargo/config.toml; \
    fi; \
    echo "$arch-unknown-linux-musl" > /target && rustup target add "$(cat /target)"

# The dependencies on their own first: they are only built again when they
# change, not after every edit.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && \
    cargo build --release --locked --target "$(cat /target)" && rm -r src

COPY build.rs ./
COPY src ./src
COPY web ./web
ARG VERSION=dev
RUN touch src/main.rs && \
    KANSHI_VERSION=$VERSION cargo build --release --locked --target "$(cat /target)" && \
    cp "target/$(cat /target)/release/kanshi" /kanshi

# Runtime stage. The web assets are embedded in the binary, so the image is one
# static file and nothing else — no shell, no package manager, no CVE surface.
FROM scratch

ARG VERSION=dev
LABEL org.opencontainers.image.title="kanshi" \
      org.opencontainers.image.description="A one-page, mobile-first glance at a homeserver: CPU, memory, a storage treemap and Docker containers." \
      org.opencontainers.image.source="https://github.com/rene-roid/kanshi" \
      org.opencontainers.image.licenses="AGPL-3.0-only" \
      org.opencontainers.image.version="${VERSION}"

COPY --from=build /kanshi /kanshi

# The Compose file mounts the host's / here; the storage map then finds the
# host's drives under /hostfs/mnt on its own.
ENV KANSHI_HOST_ROOT=/hostfs

# Folder sizes and history are kept here, so a restart does not walk the disk
# again and an update forgets nothing. The root filesystem is read-only, so
# this has to be a volume.
ENV KANSHI_STORAGE_CACHE=/data/storage.cache
ENV KANSHI_HISTORY_DIR=/data/history
# What is changed in the dashboard's settings is saved next to this file.
ENV KANSHI_CONFIG=/data/kanshi.env
VOLUME /data

EXPOSE 8100

# The probe is the binary itself: a scratch image has no curl to call. It asks
# 127.0.0.1, which is listened on in every access mode. Starting a container
# process costs far more than the question it asks, so after the first answer
# it is not asked often.
HEALTHCHECK --interval=5m --timeout=5s --start-period=30s --start-interval=2s --retries=2 \
  CMD ["/kanshi", "-healthcheck"]

ENTRYPOINT ["/kanshi"]
