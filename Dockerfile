# seafgw gateway image: seafgwd + Samba.
#
#   docker build -t seafgw .
#
# Run it with /dev/fuse and CAP_SYS_ADMIN; see deploy/docker-compose.yml.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY third_party third_party
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p seafgwd \
 && install -m755 target/release/seafgwd target/release/seafgwctl /usr/local/bin/

FROM ubuntu:24.04
# The image's own user "ubuntu" (uid 1000) is removed, so that gateway
# users can have the uids that NFS clients use.
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        samba fuse3 ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* \
 && rm -f /etc/samba/smb.conf \
 && (userdel -r ubuntu 2>/dev/null || true)
COPY --from=build /usr/local/bin/seafgwd /usr/local/bin/seafgwctl /usr/local/bin/
COPY deploy/gateway/smb.conf /etc/samba/smb.conf
COPY deploy/gateway/entrypoint.sh /usr/local/bin/seafgw-entrypoint
COPY LICENSE README.md /usr/share/doc/seafgw/
VOLUME ["/var/lib/seafgw", "/var/lib/samba"]
EXPOSE 445 2049
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/seafgw-entrypoint"]
