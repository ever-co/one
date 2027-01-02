# The conformance image (spec 024 / H03): one static binary and nothing else.
#   docker build --build-arg BUILD=v1 -t <registry>/conformance:v1 tools/conformance-image
# Two builds (`BUILD=v1`, `BUILD=v2`) differ only in a variable, so they have two digests: the
# suite's "update the image" goes from one to the other.
ARG RUST_IMAGE=rust:1.101.0-alpine

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The Alpine toolchain targets musl: the binary is static.
RUN cargo build --release --locked

FROM scratch
ARG BUILD=v1
COPY --from=build /src/target/release/conformance /bin/conformance
COPY --from=build /src/target/release/conformance /bin/echo
COPY --from=build /src/target/release/conformance /bin/cat
COPY --from=build /src/target/release/conformance /bin/printenv
ENV PATH=/bin EVER_CONFORMANCE_BUILD=${BUILD}
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/bin/conformance"]
