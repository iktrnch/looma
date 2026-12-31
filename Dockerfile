FROM rust:1.94-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock build.rs ./
COPY migrations/ migrations/
COPY prompts/ prompts/
COPY src/ src/
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 2770 -o 1000 -g 1000 /var/lib/looma /var/lib/looma/git \
    && install -d -m 0755 /etc/looma /run/looma/sandboxes
COPY --from=build /build/target/release/looma /usr/local/bin/looma
USER 1000:1000
WORKDIR /etc/looma
ENV LOOMA_SETUP_DIR=/var/lib/looma/setup LOOMA_CONTAINER=1
EXPOSE 5661 5662
ENTRYPOINT ["/bin/sh", "-c", "umask 077; exec /usr/local/bin/looma \"$@\"", "looma"]
CMD ["run"]
