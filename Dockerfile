# syntax=docker/dockerfile:1
# check=error=true

FROM --platform=$BUILDPLATFORM rust:1.100.0-alpine@sha256:8d0e82abfdf9a38071e07cabc5afba4ddbe077631a80e4e742a760c38beadc33 AS build

COPY --from=tonistiigi/xx:1.10.0@sha256:40fe21f44bb8cddf1eb1226db190d0a984118f62ee02a91b77d99448d28264a6 /usr/bin /usr/bin/

RUN apk add --no-cache clang~=22 lld~=22

ARG TARGETPLATFORM

# The clang package for the host architecture can cross-compile to any target,
# and pulls in headers for the host architecture. However, headers for the
# target architecture must be installed separately when architectures don't
# match.
RUN xx-apk add --no-cache musl-dev~=1

WORKDIR /src
COPY . .

RUN --mount=type=cache,target=/root/.cargo/git/db \
  --mount=type=cache,target=/root/.cargo/registry/cache \
  --mount=type=cache,target=/root/.cargo/registry/index \
  xx-info env && \
  xx-cargo build --release --locked --features=__private_mimalloc_global_allocator && \
  xx-verify "/src/target/$(xx-cargo --print-target-triple)/release/oxipng" && \
  cp "/src/target/$(xx-cargo --print-target-triple)/release/oxipng" /src/target/oxipng

FROM scratch AS final

LABEL org.opencontainers.image.title="Oxipng"
LABEL org.opencontainers.image.description="Multithreaded PNG optimizer written in Rust"
LABEL org.opencontainers.image.authors="Joshua Holmer <jholmer.in@gmail.com>"
LABEL org.opencontainers.image.licenses="MIT"
LABEL org.opencontainers.image.source="https://github.com/oxipng/oxipng"

COPY --from=build /src/target/oxipng /usr/local/bin/oxipng

WORKDIR /work
ENTRYPOINT [ "oxipng" ]
CMD [ "--help" ]
