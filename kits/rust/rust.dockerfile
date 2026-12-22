FROM rust:trixie AS toolchain

RUN rustup component add rustfmt clippy

RUN mkdir -p /out/usr/local/bin && \
    for tool in cargo rustc rustup rustfmt cargo-fmt cargo-clippy clippy-driver rustdoc; do \
        printf '#!/bin/sh\nexport RUSTUP_HOME=/usr/local/rustup\nexport CARGO_HOME="$HOME/.cargo"\nexport PATH="/usr/local/cargo/bin:$PATH"\nexec /usr/local/cargo/bin/%s "$@"\n' "$tool" \
            > "/out/usr/local/bin/$tool"; \
        chmod +x "/out/usr/local/bin/$tool"; \
    done

FROM scratch

COPY --from=toolchain /usr/local/cargo /usr/local/cargo
COPY --from=toolchain /usr/local/rustup /usr/local/rustup
COPY --from=toolchain /out/ /
