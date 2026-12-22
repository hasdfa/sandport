FROM rust:1.99.1-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS server
WORKDIR /build
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
RUN cargo build --locked --release --jobs 4

FROM oven/bun:1.5.0-slim@sha256:87bb0c95059d336a4f0eeb75385e4035a6027e7323ac0d91587c2fa83e44123d AS ui
WORKDIR /build
COPY package.json bun.lock ./
RUN bun install --frozen-lockfile --ignore-scripts
COPY index.html tsconfig.json vite.config.ts ./
COPY src ./src
RUN bun run build

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --from=server /build/target/release/sandport-dashboard /usr/local/bin/
COPY --from=ui /build/dist /srv/dashboard
ENV DASHBOARD_DIST=/srv/dashboard
USER 65532:65532
EXPOSE 8788
ENTRYPOINT ["sandport-dashboard"]
