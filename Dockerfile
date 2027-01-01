# The build stages run on the machine that builds and cross-compile when the target is another architecture.
# Keep the Rust version the same as in rust-toolchain.toml.
FROM --platform=$BUILDPLATFORM rust:1.101.0-slim-trixie@sha256:80ef3a39857119e38e07dec5b547e64e0834a0454a94786fd3b4addf82d18f97 AS rust

# One stage per architecture, because the names differ. On a machine of the same architecture these are the normal
# compiler and target.
FROM rust AS rust-amd64
ENV CARGO_BUILD_TARGET=x86_64-unknown-linux-gnu \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    COMPILER_PACKAGES="gcc-x86-64-linux-gnu libc6-dev-amd64-cross"

FROM rust AS rust-arm64
ENV CARGO_BUILD_TARGET=aarch64-unknown-linux-gnu \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    COMPILER_PACKAGES="gcc-aarch64-linux-gnu libc6-dev-arm64-cross"

FROM rust-${TARGETARCH} AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends ${COMPILER_PACKAGES} \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add ${CARGO_BUILD_TARGET}
WORKDIR /build

# Build the dependencies with an empty program first, so that this layer is reused until they change.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked

# Cargo looks at the modification time, and that of the real file can be older than the empty program.
COPY src src
RUN touch src/main.rs \
    && cargo build --release --locked \
    && cp target/${CARGO_BUILD_TARGET}/release/warden-secret-operator /warden-secret-operator

# Has glibc of the same Debian release as the build stage and CA certificates, but no shell.
FROM gcr.io/distroless/cc-debian13:latest@sha256:d3060f1f46d2e4b2e11b5dfc1244df4402ec9f3e3cc2ecca5eae6bd1ee76890a
COPY --from=build /warden-secret-operator /warden-secret-operator
# Without a group this would be the root group.
USER 200000:200000
WORKDIR /
CMD ["/warden-secret-operator"]
