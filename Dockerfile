# seafgw gateway image: seafgwd + Samba + the Samba VFS module vfs_seafile.
#
#   docker build -t seafgw .
#
# With the default SMB back end (SEAFGW_SMB_BACKEND=vfs) the container
# needs no FUSE. With SEAFGW_SMB_BACKEND=fuse, run it with /dev/fuse and
# CAP_SYS_ADMIN; see deploy/docker-compose.yml.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY third_party third_party
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p seafgwd \
 && install -m755 target/release/seafgwd target/release/seafgwctl /usr/local/bin/

# vfs_seafile must be built with the source of the same Samba version as
# the smbd of the runtime image, so both stages use the Ubuntu package.
FROM ubuntu:24.04 AS vfs
RUN sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/ubuntu.sources \
 && apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get build-dep -y samba \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends dpkg-dev
WORKDIR /build
RUN apt-get source samba >/dev/null && mv samba-*/ samba
COPY adapters/samba-vfs adapters/samba-vfs
RUN adapters/samba-vfs/build.sh /build/samba /out \
 && dpkg-parsechangelog -l samba/debian/changelog -S Version > /out/samba.version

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
COPY --from=vfs /out/vfs_seafile.so /out/samba.version /tmp/
# Stop here if apt gave the two stages different Samba versions.
RUN test "$(dpkg-query -W -f='${Version}' samba)" = "$(cat /tmp/samba.version)" \
 && dir=$(smbd -b | sed -n 's/^ *MODULESDIR: //p')/vfs \
 && mkdir -p "$dir" && mv /tmp/vfs_seafile.so "$dir/seafile.so" \
 && rm /tmp/samba.version
COPY deploy/gateway/smb.conf /etc/samba/smb.conf
COPY deploy/gateway/shares/ /etc/samba/seafgw/
COPY deploy/gateway/entrypoint.sh /usr/local/bin/seafgw-entrypoint
COPY LICENSE README.md /usr/share/doc/seafgw/
VOLUME ["/var/lib/seafgw", "/var/lib/samba"]
EXPOSE 445 2049
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/seafgw-entrypoint"]
