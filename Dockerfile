FROM rust:1.100-bookworm AS builder

WORKDIR /src
COPY . .
RUN cargo build --release -p edger-orchestrator --bin edger --features otel

# O dist do frontend é estático e plataforma-neutro: rodar este estágio
# na plataforma do BUILDER evita emular o bun x86_64, que exige AVX2 e
# morre com SIGILL sob QEMU/Rosetta em cross-builds.
FROM --platform=$BUILDPLATFORM oven/bun:1.4.5 AS frontend-builder

WORKDIR /src/workers
COPY workers/package.json workers/bun.lock ./
COPY workers/ui ./ui
COPY workers/core/cpanel ./core/cpanel
COPY workers/core/webide ./core/webide
RUN bun install --frozen-lockfile && bun run build

# The engine of EDGER_JS_RUNTIME=workerd. The version is the one that CI tests:
# change both together, with the two hashes.
FROM rust:1.100-bookworm AS workerd

ARG TARGETARCH
ARG WORKERD_VERSION=1.20261223.1
WORKDIR /workerd
RUN set -eu; \
    case "${TARGETARCH:-$(dpkg --print-architecture)}" in \
      amd64) package=workerd-linux-64; hash=b0504de2040bb5abfd552f88cfb60b7965bf5aef67dd013202c39aa7054e9285 ;; \
      arm64) package=workerd-linux-arm64; hash=5d24990a93a44970c9523d15e4b72f9ecf6ce7073e2e848cccc7384380651895 ;; \
      *) echo "no workerd for this architecture" >&2; exit 1 ;; \
    esac; \
    curl --fail --silent --show-error --location --retry 3 --output workerd.tgz \
      "https://registry.npmjs.org/@cloudflare/${package}/-/${package}-${WORKERD_VERSION}.tgz"; \
    echo "${hash}  workerd.tgz" | sha256sum --check; \
    tar --extract --file workerd.tgz --no-same-owner --strip-components=2 package/bin/workerd; \
    chmod 0755 workerd

# Pin Deno: the bundle cache key includes `deno --version`, so a new version
# rebuilds every worker version's bundle on first boot.
FROM denoland/deno:debian-2.9.10

LABEL org.opencontainers.image.source="https://github.com/djalmajr/edger" \
      org.opencontainers.image.licenses="O'Saasy-1.0"

USER root
WORKDIR /app

COPY --from=builder /src/target/release/edger /usr/local/bin/edger
COPY --from=workerd /workerd/workerd /usr/local/bin/workerd
# workerd does not start without them; Deno has its own.
COPY --from=workerd /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY workers/core/cpanel/manifest.yaml /opt/edger/core-workers/cpanel/manifest.yaml
COPY --from=frontend-builder /src/workers/core/cpanel/dist /opt/edger/core-workers/cpanel/dist
COPY workers/core/webide/manifest.yaml /opt/edger/core-workers/webide/manifest.yaml
COPY --from=frontend-builder /src/workers/core/webide/dist /opt/edger/core-workers/webide/dist

RUN groupadd --system --gid 10001 edger \
    && useradd --system --uid 10001 --gid 10001 --home-dir /app --shell /usr/sbin/nologin edger \
    && mkdir -p /app/workers /app/core-worker-overlays \
    && chown -R edger:edger /app \
    && chmod -R a-w /opt/edger/core-workers

ENV DENO_DIR=/tmp/deno \
    EDGER_JS_RUNTIME=process \
    EDGER_CORE_WORKER_DIR=/opt/edger/core-workers \
    EDGER_CORE_WORKER_OVERLAY_DIR=/app/core-worker-overlays \
    HOME=/tmp \
    PORT=3000 \
    RUNTIME_WORKER_DIRS=/app/workers

EXPOSE 3000
VOLUME ["/app/workers", "/app/core-worker-overlays"]
USER 10001:10001
ENTRYPOINT ["edger"]
