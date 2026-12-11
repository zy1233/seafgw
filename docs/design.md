# Seafile 多协议读写网关设计方案

2026-12-11

建议：在一台 Linux 网关机上运行 seafgwd。它用 Rust 写的核心库 libseafgw，通过 Seafile 现有的 HTTP 同步协议读写资料库，对外提供 SMB 和 NFS。Windows、macOS、Linux 用系统自带的客户端挂载。目标服务器是 Seafile Pro 13.0（当前最新正式版）。seaf-server 不改；seahub 只加一个网关代签令牌的接口。

## 目标与范围

**目标：**

- Windows、Linux、macOS 用系统自带的 SMB（或 NFS）客户端挂载 Seafile 资料库，并且可以读写。客户机不装软件。
- 每个用户用自己的 Seafile 身份访问。服务器端的共享权限、只读共享、Pro 文件夹权限、配额都有效。
- 网关和 Seafile Pro 文件锁联动：网关里正在编辑的文件，其他客户端看到“已锁定”；别人锁住的文件，网关里只能只读打开。
- 一个核心库处理所有与 Seafile 的读写；每种协议只写一个薄的适配层。
- 不修改 seaf-server。seahub 只增加一个网关代签令牌的接口。

**部署形态：只做网关模式。** 一台 Linux 网关机运行 seafgwd，对外提供 SMB 和 NFS。Windows 资源管理器“映射网络驱动器”、macOS Finder“连接服务器 smb://”、Linux `mount -t cifs` 或文件管理器都能直接挂载。

**本期不做：**

- 加密资料库。核心库在列出资料库时跳过它们。
- 本机挂载（在用户电脑上装 FUSE、FUSE-T 或 WinFsp）。这部分和 SeaDrive 重叠，不做。
- 针对 Seafile CE 的专门适配。设计按 Pro 的接口来做；在 CE 上没有文件锁联动。
- 修改 seaf-server、数据库表或块存储格式。
- 资料库历史、回收站、分享链接等 Seafile 专有功能，用户继续在 Web 端操作。

**一致性承诺：** 关闭后打开一致（close-to-open），和 NFS 相同。一个用户关闭文件后，其他协议、其他 Seafile 客户端在几秒内看到新内容。同时修改同一文件时，Seafile 保留双方内容，生成冲突副本，不丢数据。

## 总体架构

```text
 Windows / macOS / Linux 客户端（系统自带 SMB、NFS 客户端）
                 │
 ┌───────────────┴────────────────────────────────────┐
 │ 适配层：Samba（FUSE 挂载 / VFS 模块）、NFS（进程内）、NFS-Ganesha FSAL │
 ├────────────────────────────────────────────────────┤
 │ 核心库 libseafgw：目录树、缓存、提交队列、inode 表、文件锁   │
 └───────────────┬────────────────────────────────────┘
                 │ HTTP 同步协议（seafhttp）+ Web API v2.1
 ┌───────────────┴────────────────────────────────────┐
 │ Seafile 服务器（seaf-server 不改；seahub 加代签令牌插件）   │
 └────────────────────────────────────────────────────┘
```

客户端只看到标准协议。缓存、提交队列、inode 表只存在 seafgwd 一处，所有协议共用。Seafile 服务器只看到一个用用户令牌访问的同步客户端。

## 与 Seafile 的对接方式

选择：**走 HTTP 同步协议（seafhttp），即桌面客户端和 SeaDrive 用的协议；资料库列表、Pro 文件锁走 Web API v2.1；用户令牌由 seahub 新增的网关代签接口签发。** 不直连 seaf-server 的 RPC 和块存储。

| 方式 | 优点 | 缺点 |
| --- | --- | --- |
| A. 服务器内直连：searpc RPC + 直接读块存储和数据库（SeafDAV、seaf-fuse 的做法） | 读最快；可以代任何用户操作，不需要用户令牌 | 必须装在 Seafile 服务器上或共享其存储和数据库；绑定服务器内部结构，升级易坏；`put_file` 每次一个 commit，没有批量提交 |
| **B. HTTP 同步协议（选用）** | 网关可以单独部署，不必装在 Seafile 服务器上；按用户令牌，服务器做权限检查；一次 commit 可以带多个改动；只上传缺少的块（去重）；服务器负责合并 | 网关要按用户拿令牌；要自己实现 fs 对象、块切分、打包上传 |
| C. 只用 Web API v2.1（rclone 的做法） | 最简单 | 每个文件操作一个 commit；改文件要整文件上传；目录遍历慢 |

**选 B 的理由：**

1. 网关单独部署，不需要装在 Seafile 服务器上，也不需要共享它的存储和数据库。A 必须这样做，而且绑定服务器内部结构。
2. 写入可以批量：几秒内的多个改动做成一个 commit，避免“提交风暴”。
3. 服务器已经处理并发：`PUT /repo/<id>/commit/HEAD?head=<新 commit>` 的处理函数 `put_update_branch_cb()` 在 head 已经变化时调用 `fast_forward_or_merge()` 做三方合并，同一文件冲突时生成冲突副本。网关不需要自己写合并逻辑。
4. 协议稳定：所有桌面客户端版本都依赖它，服务器升级时会保持兼容。
5. 权限由服务器判断（`permission-check`、`quota-check`），网关不会越权。

**用到的同步协议接口**（均在 seafile-server `server/http-server.c` 中）：

- `GET commit/HEAD`、`GET commit/<id>`：读 head 和 commit。
- `GET fs-id-list`、`POST pack-fs`：批量取目录和文件对象。
- `GET block/<id>`、`GET block-map/<file id>`：取块和块大小列表，用于按偏移随机读。
- `POST check-fs`、`POST check-blocks`：上传前查服务器缺哪些对象。
- `POST recv-fs`、`PUT block/<id>`、`PUT commit/<id>`、`PUT commit/HEAD`：上传对象、块、commit，然后更新 head。
- `GET permission-check`、`GET quota-check`：写之前检查权限和配额。

**令牌：** 网关为每个用户向 seahub 的网关代签接口取一个用户 API 令牌，再用它为每个资料库换取同步令牌（和桌面客户端相同）。细节见“按用户鉴权”。

## 核心库 libseafgw 设计

核心库把 Seafile 的“整库快照”模型包装成一个带 inode 的 POSIX 风格文件系统。读走不可变对象缓存，写走本地暂存文件，关闭后批量提交。

### 模块

| 模块 | 职责 |
| --- | --- |
| `transport` | 同步协议和 Web API 客户端：HTTP/2 连接池、重试、限速、令牌刷新 |
| `objects` | commit、目录、文件对象的解析与生成（格式和 seafile-server 里 `common/fs-mgr.c`、`common/commit-mgr.c` 一致） |
| `chunker` | 内容定义分块（CDC），参数和 seafile-server `common/cdc` 相同（桌面客户端也用这组参数），这样服务器能去重 |
| `cache` | 磁盘上的对象缓存和块缓存（按 ID 存放，不可变，LRU 淘汰）；内存里的目录缓存 |
| `inode` | 稳定 inode 表（SQLite）：路径 ↔ inode，改名时更新 |
| `overlay` | 未提交改动的覆盖层：读的时候先看覆盖层，再看已提交的树 |
| `committer` | 每个资料库一个提交队列：合并改动、建新目录树、上传、更新 head |
| `watcher` | 发现远端变化：轮询 `commit/HEAD`，有通知服务器时订阅库更新事件 |
| `session` | 每个用户一个会话：令牌、可见的资料库、权限缓存 |
| `capi` | 稳定的 C ABI，给 Samba VFS、nfs-ganesha FSAL 等 C 宿主使用 |

### 对外 API（Rust trait，同时导出 C ABI）

```
session_open(server_url, seafile_user) -> Session   // 令牌由网关代签接口取得
list_libraries(session) -> [Library]          // 跳过加密库
lookup(lib, parent_ino, name) -> Attr
getattr(ino) -> Attr                          // size, mtime, mode, ino
setattr(ino, truncate?, mtime?) -> Attr
readdir(dir_ino, cookie) -> ([Entry], next_cookie)
open(ino, flags) -> Fh                        // 写入打开时自动加 Pro 文件锁
read(fh, offset, len) -> bytes
write(fh, offset, data) -> n
flush(fh) / fsync(fh)                         // fsync 等到本文件提交成功
release(fh)                                   // 提交成功后解锁
create(lib, parent_ino, name, mode) -> (Attr, Fh)
mkdir / unlink / rmdir
rename(src_parent, src_name, dst_parent, dst_name, flags)
statfs(lib) -> 配额和用量
lock(ino) / unlock(ino) / lock_status(ino)    // 必需，映射到 Pro 文件锁
sync(lib)                                     // 立即提交
subscribe(callback)                           // 失效通知：哪些 inode 变了、哪些锁变了
```

所有调用都带用户会话。适配层只负责协议，不直接接触 Seafile 对象。

### 读路径

1. `lookup`、`readdir` 从当前 head 的根目录对象往下走。目录对象按 ID 不可变，缓存后永不失效，只需要知道 head 是否变化。
2. 缓存未命中时用 `pack-fs` 一次取一批目录和文件对象，减少往返。
3. `read` 用 `block-map` 得到每块大小，算出偏移落在哪些块上，只下载这些块。块存进磁盘缓存，下次直接读本地文件。
4. 顺序读时预取后面 2 到 4 个块。

### 写路径与批量提交

1. `open` 写模式：在暂存目录建一个暂存文件。带 `O_TRUNC` 时为空文件；否则先从缓存拼出原内容（写时复制）。
2. `write` 只写暂存文件，不访问网络。
3. `release`（关闭）时，把“路径 → 暂存文件”放进覆盖层和该资料库的提交队列。从这一刻起，本网关上的读者就能看到新内容。
4. 提交器按去抖规则合并：该库 2 秒没有新改动，或第一个改动已等 10 秒，或已积累 500 个改动，就开始一次提交（数值可配置）。
5. 提交步骤：分块 → `check-blocks` 找出服务器缺的块 → 上传缺的块 → 生成新的文件对象和沿路径的目录对象 → `check-fs` / `recv-fs` → `PUT commit/<id>` → `PUT commit/HEAD?head=<id>`。
6. 成功后清理覆盖层对应条目，删除暂存文件。失败就保留在队列里重试；网关重启后从磁盘上的队列恢复。
7. `fsync` 和 SMB 的 flush 请求：等到包含该文件的提交成功再返回，给需要持久化保证的应用使用。

rename、unlink、mkdir、rmdir 也作为改动进入同一个队列，所以“写临时文件再改名覆盖”这种保存方式通常落在同一个 commit 里。

### 远端变化与缓存失效

- 每个已挂载的资料库每 5 秒请求一次 `commit/HEAD`（很便宜）。服务器部署了通知服务器（notification-server）时，改为订阅库更新事件，事件到达后立刻检查。
- head 变了：对比新旧根目录，只让变化的路径失效，并通过 `subscribe` 回调通知适配层（FUSE 的 `notify_inval`、Samba 的变更通知、NFS 的属性缓存超时）。

### 冲突与锁

- **并发修改：** 提交时如果 head 已变，服务器自动三方合并；同一文件双方都改时，服务器保留一份，另一份变成冲突副本（文件名带 SFConflict 标记）。网关下一次刷新后，用户在目录里能看到这个副本。
- **同一网关内：** SMB 的共享模式、oplock、字节范围锁由 Samba 自己管理（跨 smbd 进程也有效）；NFSv4 的锁由 nfs-ganesha 管理。核心库不重复实现。
- **跨网关、跨 Seafile 客户端：Pro 文件锁联动（必需，M2 起）。** Pro 文件锁是整文件、按用户的锁。
  - 加锁：SMB 以写入或拒绝写共享的方式打开文件时，核心库先调用 Web API v2.1 的文件锁接口给该文件加锁，成功后才返回打开成功。Office 打开文档时也会这样打开原文件，所以 Word、Excel 编辑中的文件在 Web 端和桌面客户端都显示为已锁定。
  - 解锁：文件关闭，并且包含它的提交成功后解锁。网关重启后，按磁盘上的记录清理自己留下的锁。
  - 别人锁住的文件：网关里只能只读打开；写入打开返回共享冲突（sharing violation），Windows 显示“文件正被他人使用”。
  - 锁状态：`watcher` 在 head 变化或定时检查时刷新锁列表，锁变化通过 `subscribe` 通知适配层。
  - 参考实现：fork 里的 `daemon/filelock-mgr.c`（桌面客户端的锁同步）。锁的过期和续锁规则在 M2 前按 Pro 13.0 确认；只参考它的行为，不复制代码。

### 按用户鉴权

- 每个用户一个会话，用该用户自己的 Seafile API 令牌。服务器按这个身份检查权限，网关不需要自己维护权限规则。
- **令牌来源：网关代签。** SMB 用 Kerberos 或 NTLM 认证，网关拿不到明文密码，不能替用户登录 Seafile。所以在 seahub 加一个只有已登记的网关能调用的接口，为指定用户签发令牌。
  - 登记网关：管理员在 seahub 后台登记网关，给它签发一张客户端证书，并限定来源 IP，可选限定能代签的用户组。网关调用代签接口时用 mTLS 双向认证：seahub 前面的 nginx 校验客户端证书，把证书指纹放进请求头转给 seahub，插件再核对指纹是否属于已登记的网关。
  - 签发：用户第一次通过 SMB 访问时，seafgwd 用网关凭据请求代签接口（暂定 `POST /api/v2.1/seafgw/user-token/`），参数是 Seafile 账号。seahub 签发一个设备令牌（和桌面客户端用的 TokenV2 同类），设备名为“seafgw@网关名”。
  - 撤销：用户或管理员在 Web 端“已连接设备”里删除这个设备。网关下一次请求得到 401，就断开该用户的会话。
  - 审计：每次签发都记日志（网关、用户、时间、来源 IP）。
  - 保存：令牌在网关上加密存放，只在内存里明文使用。
- **用户名对应：** SMB 和 Seafile 接同一个 LDAP/AD。smbd 认证后的用户名（如 `DOMAIN\zhang`）按配置规则映射成 Seafile 账号。
- **安全边界：** 网关凭据能代表任何用户，必须单独保护：凭据文件只有 seafgwd 能读，网关机只开放 SMB、NFS 和管理端口。
- **seahub 改动的形式：** 做成独立的 Django app，放在本仓库 `seahub-plugin/`，通过 `seahub_settings.py` 加载，不改 seahub 原有代码。Pro 版 seahub 能否这样加载、TokenV2 的签发函数能否直接调用，要在 M0 阶段先在 Pro 13.0 上验证。

### 稳定 inode

Seafile 的文件 ID 是内容哈希，每次修改都会变，不能当 inode。核心库给每个“资料库 + 路径”分配一个递增的 inode，存在本地 SQLite 里；改名时只改路径，inode 不变。NFS 文件句柄 = 资料库序号 + inode，网关重启后仍然有效。

## 协议适配层

所有适配层都运行在同一个守护进程 seafgwd 里，或者通过本机 Unix 套接字连到它。这样一台机器只有一份缓存、一个提交队列，不同协议看到同样的内容。

| 协议 | 选用实现 | 运行方式 | 客户端 | 优先级 |
| --- | --- | --- | --- | --- |
| SMB 2/3 | Samba + 自写 VFS 模块 `vfs_seafile`（C） | smbd 内的模块通过套接字调用 seafgwd | Windows、macOS、Linux 自带 | 高 |
| NFSv3 | Rust `zerofs_nfsserve` 库（`nfsserve` 的维护分支），进程内 | seafgwd 直接监听 | Linux、macOS 自带 | 中 |
| NFSv4.1 | nfs-ganesha + 自写 FSAL（C） | ganesha 内的模块通过套接字调用 seafgwd | Linux、macOS | 低 |
| FUSE | Rust `fuser` 库，进程内 | 网关内部底座：MVP 阶段每个用户一个挂载点，给 Samba 导出；M4 起默认由 vfs\_seafile 代替，FUSE 仍可选（`SEAFGW_SMB_BACKEND=fuse`） | 不直接对外 | 高（MVP） |

### SMB：为什么用 Samba VFS 模块

- Samba 是唯一成熟、功能完整的开源 SMB3 服务器：AD 域成员、Kerberos、oplock 和 lease、持久句柄、macOS 专用扩展（`vfs_fruit`）都已经有。
- VFS 模块是 Samba 的标准扩展方式，已有 `vfs_ceph`、`vfs_glusterfs` 这样“后端不是本地磁盘”的先例。
- 不选 ksmbd：它是内核里的 SMB 服务器，只能导出本地路径，必须叠在 FUSE 上，而且没有 macOS 扩展。
- 不选自写 SMB 服务器：协议太大，安全风险高。
- 难点：Samba 为每个客户端连接启动一个 smbd 进程。所以 `vfs_seafile` 只做转发，状态全部留在 seafgwd。写入的数据走“文件描述符传递”：seafgwd 打开暂存文件，通过 `SCM_RIGHTS` 把描述符交给 smbd，smbd 直接 `pwrite`，不经过套接字拷贝。
- MVP 先不写 VFS 模块：每个用户一个 FUSE 挂载点（用该用户的令牌），Samba 的共享路径指向 `/srv/seafgw/%U`，smbd 以该用户身份访问。这样第一版就有按用户鉴权，只是多一层 FUSE。

### Samba VFS 模块 vfs\_seafile（M4）

M4 起网关镜像默认用 `vfs_seafile`（`SEAFGW_SMB_BACKEND=vfs`），容器不再需要 `/dev/fuse` 和 `CAP_SYS_ADMIN`。M2 的 FUSE 方式仍可选（`SEAFGW_SMB_BACKEND=fuse`）。

- **进程关系：** 每个 smbd 进程连接（tree connect）时，模块以 root 身份连到 seafgwd 的 Unix 套接字 `/run/seafgw/vfs.sock`（权限 0600，seafgwd 用 `SO_PEERCRED` 检查对方 uid 为 0），发送 HELLO 和 Samba 已认证的用户名。之后这个连接上的请求都按该用户的会话执行。会话状态、缓存、提交队列都在 seafgwd 里，模块只保存当前目录和一份 2 秒的目录列表缓存。
- **协议：** 长度前缀的二进制帧（小端）。操作：STAT、LIST、OPEN、CLOSE、MKDIR、UNLINK、RMDIR、RENAME、TRUNCATE、UTIMES、STATFS。格式写在 `crates/seafgwd/src/vfs.rs` 开头。
- **文件数据不走套接字：** OPEN 的回复带一个文件描述符（`SCM_RIGHTS`）。写打开时是暂存文件（与 FUSE、NFS 共用同一个写入句柄）；读打开时，已在暂存区的文件直接打开，否则 seafgwd 把块缓存里的内容拼成一个临时文件（已删除，只剩描述符）再交出。smbd 用默认 VFS 函数对这个描述符做 `pread`、`pwrite`、异步 IO、字节范围锁，速度与本地磁盘共享相同。
- **写入跟踪：** 模块拦截 `pwrite`、异步写、`recvfile`、`ftruncate`、`fallocate`，在 CLOSE 时告诉 seafgwd 文件是否被写过。没写过的文件不会产生新版本。客户端在打开期间设的修改时间（SetFileTime）在 CLOSE 时一起发送，seafgwd 在发布后再设置，所以不会被发布时间覆盖。
- **目录和路径句柄：** 目录、`O_PATH` 打开不需要真实描述符，用 `vfs_fake_fd()` 占位（与 Samba 自带的 `vfs_glusterfs` 做法相同）。`have_proc_fds` 设为 false，Samba 按路径重新打开。
- **属性：** 设备号固定，inode 用 seafgwd 的稳定 inode，uid/gid 是当前用户。权限位只给属主：可写资料库 `rwx`，只读资料库 `r-x`。Samba 把 `rwx` 映射为完全控制，Windows 用户对自己的文件可以删除、改时间、运行程序。chmod、chown 被忽略。
- **不支持（与 FUSE 方式相同）：** 扩展属性和备用数据流（`ea support = no`）、NT ACL、DOS 属性（只读、隐藏、系统；归档属性固定为有）、符号链接、硬链接、配额查询。
- **一个资料库一个共享：** `seafile:path = /资料库/目录` 把共享的根设到某个资料库或目录，默认是资料库列表。
- **seafgwd 重启：** 模块在下一次请求时自动重连。重启前打开的文件句柄在 seafgwd 一侧已关闭，这些文件里未关闭的写入会丢失；客户端需要重新打开文件。
- **编译：** 模块必须用与运行时 smbd 完全相同版本的 Samba 源码编译（VFS 接口每个版本都变，Debian/Ubuntu 的私有库还带发行版后缀的符号版本）。镜像的构建阶段用 `apt-get source samba` 取 Ubuntu 打包的同一版本源码，`adapters/samba-vfs/build.sh` 只编译这一个模块；版本不一致时构建失败。

### NFS

- 用进程内的 NFSv3（`zerofs_nfsserve`，见下），Linux 和 macOS 都能直接 `mount -t nfs`。
- NFSv3 只有 uid/gid 认证（AUTH_SYS），只能用在可信内网。网关按客户端地址（CIDR 列表）和源端口（默认要求小于 1024）过滤连接。
- uid 到 Seafile 用户：先查配置里的 `[nfs.uid_map]`，再查网关机上同 uid 的系统账号（账号可来自 LDAP/AD，经 sssd 或 winbind）。root（uid 0）和 nobody 只能通过 `uid_map` 对应。
- 导出路径 `/seafile` 下每个用户一个目录：`/seafile/<用户>/<资料库>/...`。根目录只列出调用者自己的目录。原因：NFS 客户端按文件句柄缓存目录内容，不区分 uid，所以不同用户的内容必须放在不同的目录里，句柄也不同。访问别的用户的目录得到“权限不足”。
- 文件句柄 = 用户序号（16 位）+ inode（48 位）。用户序号存在网关的 SQLite 里，inode 也持久，所以网关重启后句柄仍然有效。inode 从随机起点开始，避免重建缓存后旧句柄指到别的文件。
- 写入：NFSv3 没有 open/close，网关为每个正在写的文件保留一个写入句柄，空闲 1 秒（`write_idle_ms`）后关闭，之后走正常的批量提交。COMMIT 时立即落盘到暂存文件。网关停止时先关闭所有写入句柄。
- 不支持：符号链接、硬链接、设备文件（返回 NFS3ERR_PERM）；chmod、chown 被忽略。权限位反映资料库是否可写。
- 不用 portmapper：客户端挂载时写明端口（`port=2049,mountport=2049`）。
- 需要按用户强认证时，再做 nfs-ganesha FSAL，用 NFSv4.1 + Kerberos（M5）。

**为什么用 `zerofs_nfsserve`：** HuggingFace 的 `nfsserve` 已经不维护。`zerofs_nfsserve` 是它的维护分支，并且把调用者的 uid/gid 传给文件系统接口，网关要用它区分用户。它放在 `third_party/zerofs_nfsserve`（原代码 BSD-3-Clause，分支的修改 AGPL-3.0），本项目只加了按客户端地址过滤连接，以及 accept 出错时不退出。说明见 `third_party/zerofs_nfsserve/SEAFGW-NOTICE.md`。

### 不做 WebDAV

用户在 M3 决定不做 WebDAV。需要 WebDAV 时用 Seafile 自带的 SeafDAV。

## 语言、仓库布局、与 fork 的关系

**语言：核心库和守护进程用 Rust；Samba VFS 模块和 ganesha FSAL 用 C，各自只是几百行的转发层。**

| 选项 | 优点 | 缺点 |
| --- | --- | --- |
| **Rust（选用）** | 内存安全；有 `fuser`、`nfsserve` 现成库；能导出 C ABI 给 Samba、ganesha | 同步协议、对象格式、CDC 要按 fork 里的 C 代码重写 |
| C，直接复用 fork 的代码 | `fs-mgr`、`cdc`、`http-tx-mgr` 可以直接拿来 | 这些代码和 sync-mgr、数据库、事件循环耦合很深，拆出来工作量不小；内存安全问题要自己扛；fork 是 GPLv2-only，复制它的代码就不能和 GPLv3 的 Samba 模块合用 |
| Go，参考 seafile-server 的 `fileserver/` | 服务器的 Go 代码已有对象管理和合并 | Go 运行时不适合嵌进 smbd、ganesha 进程 |

**仓库布局（新建公开仓库 `zy1233/seafgw`，Cargo workspace）：**

```
seafgw/
  crates/              AGPL-3.0-or-later
    seafgw-core/       核心库：transport, objects, chunker, cache, inode, overlay, committer, watcher, session, lock
    seafgw-capi/       C ABI 和头文件 seafgw.h（给 C 宿主）
    seafgw-ipc/        seafgwd 与外部模块之间的本机协议（Unix 套接字）
    seafgw-fuse/       FUSE 适配（网关内部底座，MVP 用；M4 起可选）
    seafgw-nfs/        NFSv3 适配
    seafgwd/           守护进程：配置、用户会话、代签令牌存储、管理网页
  adapters/            GPL-3.0-or-later
    samba-vfs/         vfs_seafile.c，随 Samba 源码树编译
    ganesha-fsal/      FSAL_SEAFILE（后期）
  seahub-plugin/       Apache-2.0
    seafgw_token/      Django app：网关登记、mTLS 指纹校验、代签接口、审计日志
  tests/
    protocol-golden/   运行 seafile-server 和 seaf-cli（独立程序）生成对象和分块的“标准答案”，校验 Rust 实现
    e2e/               docker compose：Seafile Pro 13.0（另跑 14.0 beta）+ seafgwd + Samba，跑 smbtorture、fio、pjdfstest、锁用例
```

**与 zy1233/seafile fork 的关系：**

- fork 是桌面同步客户端，里面有 `common/fs-mgr.c`（对象格式）、`common/cdc/`（分块）、`daemon/http-tx-mgr.c`（同步协议上传下载）、`daemon/filelock-mgr.c`（Pro 文件锁）、`daemon/notif-mgr.c`（通知服务器）。因为它是 GPLv2-only，本项目只读它来理解行为，不复制代码；需要对照实现时看 seafile-server 里的同名代码（AGPLv3）。
- fork 本身不改。它的作用是参考代码和测试工具：用 seaf-cli 同步同一个资料库，检查网关写进去的内容能被官方客户端正确读出，反过来也一样。
- 服务器端不 fork seafile-server。seahub 只增加网关代签这一个接口，做成独立的 Django app 放在本仓库 `seahub-plugin/`，不改 seahub 原有代码。
- **许可证（已定）：** `crates/`（核心库、seafgwd 等）用 AGPL-3.0-or-later；`adapters/`（vfs\_seafile、FSAL）用 GPL-3.0-or-later；`seahub-plugin/` 用 Apache-2.0。理由：对象格式、CDC、合并的参考代码在 seafile-server 里，它是 AGPLv3，所以核心库跟它一致。Samba 要求 VFS 模块是 GPLv3 或更高版本，而 GPLv3 第 13 条允许和 AGPLv3 代码组合，所以两者即使链接在一起也不冲突。seahub 是 Apache-2.0，插件跟它一致。fork 是 GPLv2-only，和 GPLv3 不兼容，所以不复制它的代码，只把 seaf-cli 当独立程序用来测试。网关对外提供网络服务，AGPL 要求向用户提供源码，公开仓库就满足这一点。

## 里程碑

M0 到 M2 完成后，Windows、macOS、Linux 就能用自带 SMB 读写挂载，并且有网关代签令牌和 Pro 文件锁联动，这是 MVP。后面的里程碑是性能和覆盖面，可以按需要调整顺序。

| 里程碑 | 内容 | 完成标准 |
| --- | --- | --- |
| M0 协议核心 | `transport`、`objects`、`chunker`；只读列库、走目录、读文件；用 seafile-server 和 seaf-cli 生成标准答案 | 对象和分块结果与 C 实现逐字节一致；能读出任意非加密库的文件 |
| M1 可写核心 + Linux FUSE | 暂存文件、覆盖层、提交队列、稳定 inode、远端变化检测；`seafgw-fuse` | pjdfstest 主要用例通过；网关写入后 seaf-cli 同步结果一致；并发修改产生冲突副本而不丢数据 |
| M2 SMB 网关 MVP | 每用户一个 FUSE 挂载 + Samba 共享；seahub 网关代签接口（`seahub-plugin`）；Pro 文件锁联动；docker compose 一键部署 | Windows 资源管理器、macOS Finder、Linux `mount.cifs` 都能读写；Word、Excel 保存正常；权限与 Web 端一致；网关里正在编辑的文件在 Web 端显示已锁定；在 Web 端删除网关设备后，该用户立即断开 |
| M3 NFSv3 | `seafgw-nfs` 进程内适配 | Linux、macOS `mount -t nfs` 读写正常；网关重启后 NFS 句柄仍有效 |
| M4 原生 Samba VFS 模块 | `vfs_seafile` + IPC + 文件描述符传递，去掉 FUSE 这一层 | smbtorture 基本套件通过；吞吐量不低于 M2 的 FUSE 方案 |
| M5 可选增强 | nfs-ganesha FSAL（NFSv4.1 + Kerberos）；管理网页列出冲突副本和锁状态，支持手动解锁 | 按实际需要排期 |

## 主要风险与待定问题

| 风险 | 影响 | 应对 |
| --- | --- | --- |
| 对象格式或 CDC 参数和官方实现不一致 | 服务器拒收，或产生官方客户端读不了的对象 | 用 seafile-server 和 seaf-cli 生成标准答案做单元测试；每次提交后用 seaf-cli 同步一遍校验 |
| 提交太频繁 | 资料库历史暴涨，GC 压力大，其他客户端不停同步 | 去抖批量提交；指标里记录每库每小时 commit 数 |
| 大文件小改动（数据库文件、虚拟机镜像） | 每次关闭都要重新分块和计算哈希 | CDC 只上传变化的块；文档里明确说明不适合这类文件 |
| 网关写入尚未提交时崩溃 | 丢失最后几秒的改动 | 提交队列和暂存文件落盘，重启后恢复；`fsync` 等待提交成功 |
| 冲突副本让用户困惑 | 用户不知道哪一份是对的 | Pro 文件锁联动（M2 起）；管理网页列出最近产生的冲突副本 |
| Samba 多进程模型下 IPC 成为瓶颈 | SMB 吞吐量不足 | 文件描述符传递，数据不经过套接字；M4 实测吞吐量不低于 FUSE 方式（见 README） |
| macOS Finder 通过 SMB 访问 | Finder 写 `._*`、`.DS_Store` 和扩展属性，产生很多小提交 | Samba 开 `vfs_fruit`，元数据存进备用数据流；忽略 `._*`、`.DS_Store` 的提交（可配置） |
| 同步协议不是正式公开的 API | 服务器升级后行为变化 | 只用桌面客户端已用的接口；CI 针对多个 Seafile 版本跑端到端测试 |
| seahub 代签接口在 Pro 上的兼容性 | Pro 版 seahub 不能加载自定义 Django app，或升级后内部函数变化 | M0 阶段在 Pro 13.0 上验证；接口代码只调用 TokenV2 的签发函数；CI 同时跑 13.0 和 14.0 beta |
| 网关凭据泄露 | 持有者可以代表任何用户访问 | mTLS + 来源 IP 限制 + 审计日志；可限定能代签的用户组；网关机只开放必要端口 |
| SMB 打开方式和 Pro 文件锁不完全对应 | 锁太多（只是写一下也加锁），或锁没释放，别人只能只读 | 只在写入打开时加锁，关闭并提交后解锁；网关重启时清理自己留下的锁；管理网页可手动解锁 |

**已定决策（2026-12-11，你在文档里的答复，正文已按此修改）：**

- [x] 网关模式的用户令牌：MVP 用“在网关网页登录一次”可以接受吗？还是要一开始就改 seahub 做网关代签？使用网关代签
- [x] 目标服务器版本是 CE 还是 Pro？是否需要接 Pro 文件锁？pro，需要锁
- [x] 新仓库名称 `zy1233/seafgw` 是否合适，是否公开？名称可以，公开
- [x] 本机挂载模式是否和 SeaDrive 重叠太多，是否只做网关模式？只做网关
- [ ]

**第二轮决策（2026-12-11，你在对话里的答复）：**

- 许可证：由我定，要求互不冲突。结果是核心库 AGPL-3.0-or-later、Samba 模块 GPL-3.0-or-later、seahub 插件 Apache-2.0，理由见“与 fork 的关系”。
- 目标版本：最新版。Seafile Pro 当前最新正式版是 13.0.32（2026-12-04 发布）；14.0 还是 beta（最新 14.0.11 beta，2026-11-25）。开发按 13.0，CI 同时跑 14.0 beta，14.0 正式发布后切换。
- 网关认证：mTLS。

## 来源

- [haiwen/seafile-server](https://github.com/haiwen/seafile-server)：`server/http-server.c`（同步协议接口、`put_update_branch_cb`、`fast_forward_or_merge`）、`server/repo-op.c`（`gen_new_commit`）、`fuse/`
- [zy1233/seafile](https://github.com/zy1233/seafile)：`common/fs-mgr.c`、`common/cdc/`、`daemon/http-tx-mgr.c`、`daemon/filelock-mgr.c`、`daemon/notif-mgr.c`
- [haiwen/seafdav](https://github.com/haiwen/seafdav)：`wsgidav/seafile_dav_provider.py`
- [rclone serve nfs](https://rclone.org/commands/rclone_serve_nfs/)、[rclone seafile 后端](https://rclone.org/seafile/)
- 前一份调研：Seafile NFS/SMB 网关调研（项目文件 research/seafile-nfs-smb-gateway.md）
- [Seafile Pro 更新日志](https://plus.seafile.com/wiki/publish/seafile-wiki/v5D5/)：13.0.32（2026-12-04）、14.0.11 beta（2026-11-25），2026-12-11 查看
- seafile-server 的 `LICENSE.txt`（AGPLv3）和 zy1233/seafile 的 `LICENSE.txt`（GPLv2 + OpenSSL 例外）
