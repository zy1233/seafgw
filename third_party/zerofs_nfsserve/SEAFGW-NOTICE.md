# zerofs_nfsserve in seafgw

This is a copy of [zerofs_nfsserve](https://github.com/barre/nfsserve)
0.19.1 from crates.io. The original nfsserve code (Copyright 2023, XetData)
is under the BSD 3-Clause License (see `LICENSE`). The changes made in
zerofs_nfsserve are under AGPL-3.0. The seafgw changes below are under
AGPL-3.0-or-later, like the rest of seafgw.

seafgw changes (all in `src/tcp.rs`):

- `NFSTcpListener::set_peer_filter`: refuses connections from client
  addresses that the gateway does not allow (NFSv3 AUTH_SYS trusts the
  client, so the gateway must limit who can connect).
- A failed `accept` no longer stops the server.

The examples and the demo feature were removed.
