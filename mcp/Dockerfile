ARG RUST_VERSION=1.99
ARG DEBIAN_VERSION=trixie
FROM --platform=${BUILDPLATFORM:-linux/amd64} rust:${RUST_VERSION}-slim-${DEBIAN_VERSION} AS builder
ARG BUILD_DEPS="binutils libssl-dev pkg-config git build-essential g++"
WORKDIR /usr/src/vynil-mcp
COPY Cargo.lock .
# hadolint ignore=DL3008,DL3015
RUN mkdir -p mcp/src \
 && echo 'fn main() { println!("Dummy") }' > mcp/src/main.rs \
 && touch mcp/src/lib.rs \
 && DEBIAN_FRONTEND=noninteractive apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get -y install ${BUILD_DEPS}
COPY mcp/parent.toml ./Cargo.toml
COPY src src/
COPY mcp/Cargo.toml mcp/Cargo.toml
# Build the deps for caching purpose
RUN CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build -r --bin vynil-mcp
# Get our sources
COPY mcp mcp/
# Update the crates entrypoints so cargo is aware these should rebuild
RUN touch mcp/src/lib.rs mcp/src/main.rs \
 && cargo build -r --bin vynil-mcp \
 && strip target/release/vynil-mcp

# Finally create the target image with run-time dependencies installed
FROM debian:${DEBIAN_VERSION}-slim AS target
ARG DEB_PACKAGES="openssl ca-certificates"
# hadolint ignore=DL3027,DL3008
RUN DEBIAN_FRONTEND=noninteractive apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get -y upgrade \
 && DEBIAN_FRONTEND=noninteractive apt-get -y install --no-install-recommends ${DEB_PACKAGES} \
 && apt-get clean \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /work \
 && chown nobody:nogroup /work
COPY --from=builder /usr/src/vynil-mcp/target/release/vynil-mcp /usr/bin/vynil-mcp
USER nobody
WORKDIR /work
ENTRYPOINT ["vynil-mcp"]
