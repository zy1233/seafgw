# seafgw

seafgw 是 Seafile 的多协议读写网关。它在一台 Linux 网关机上运行，
通过 Seafile 的 HTTP 同步协议读写资料库，并对外提供 SMB 和 NFSv3。
Windows、macOS、Linux 用系统自带的客户端挂载，客户机不需要安装软件。

状态：开发中（MVP）。本仓库还不能用于生产。

## 工作方式

1. 用户用 SMB 连接网关的共享 `seafile`。
2. Samba 的 VFS 模块 `vfs_seafile` 把已认证的用户名发给 seafgwd。
3. seafgwd 向 seahub 插件申请这个用户的设备令牌（网关用 TLS 客户端证书证明身份），
   之后按这个用户的权限提供资料库。文件数据不经过套接字：seafgwd 把暂存文件或
   缓存文件的描述符交给 smbd，smbd 直接读写。
4. 读文件时按块下载并缓存。写入的文件在关闭后成批上传，一批生成一次提交
   （安静 2 秒，最多 10 秒，最多 500 个改动）。
5. 服务器上 head 已变时，服务器自动合并；同一文件两边都改时，生成冲突副本。
6. 用户在网页“已连接设备”里删除 `seafgw@<网关名>` 后，网关在一个检查周期内断开该用户。

SMB 有两种后端，用环境变量 `SEAFGW_SMB_BACKEND` 选择：

- `vfs`（默认）：Samba VFS 模块，容器不需要 `/dev/fuse` 和 `CAP_SYS_ADMIN`。
- `fuse`：M2 的方式。Samba 连接前运行 `seafgwctl mount <用户>`，
  seafgwd 把资料库挂载到 `/srv/seafgw/<用户>`，Samba 导出这个目录。

两种后端都不支持扩展属性、备用数据流、NT ACL、DOS 属性（只读、隐藏、系统）。
seafgwd 重启时，vfs 后端已打开的文件句柄失效，未关闭文件的写入会丢失。

NFSv3（默认关闭，配置 `[nfs]`）：

1. 客户端挂载 `网关:/seafile`，每个用户的资料库在 `/seafile/<用户>/` 下。
2. 网关按 uid 找用户：先查 `[nfs.uid_map]`，再查网关机上同 uid 的系统账号。
3. NFSv3 只靠客户端报的 uid，只能用在可信内网。网关只接受 `allowed_networks`
   里的地址，默认还要求源端口小于 1024。
4. 不支持符号链接和硬链接；chmod、chown 被忽略。

## 快速试用

需要 Docker（带 compose 插件）的 Linux 主机（`fuse` 后端还要能用 FUSE）。

```sh
cd deploy/demo
./demo.sh up
smbclient //127.0.0.1/seafile -p 1445 -U alice%demo-alice-smb -c ls
# Linux，NFSv3（客户端 uid 1000 对应 alice）：
sudo mount -t nfs -o vers=3,proto=tcp,port=12049,mountport=12049,mountproto=tcp,nolock 127.0.0.1:/seafile /mnt
```

演示环境用 Seafile 社区版，固定密码，只用于试用。

## 部署

- 服务器端：`deploy/server/setup-server.sh` 把插件装进 Seafile 容器并登记网关；
  `deploy/server/seafgw-tokenproxy.yml` 是做 mTLS 校验的 nginx。
- 证书：`deploy/scripts/gen-pki.sh`。
- 网关：`deploy/docker-compose.yml`，配置示例在 `deploy/gateway/`。

## 已测试

在 Seafile 社区版 13.0.32 上：

- SMB 读写、改名、删除，网页下载的文件校验值一致；
- 只读共享的资料库不能写，权限和网页一致；
- 在网页删除网关设备后，SMB 会话断开；
- Word 式保存（临时文件、两次改名）只产生一次提交；
- 两个网关同时改同一文件时，生成冲突副本；
- `tests/posix/posix_check.py` 的 30 项 POSIX 检查全部通过；
- pjdfstest（open、mkdir、rmdir、unlink、rename、truncate、ftruncate）：126 个测试文件中 71 个全部通过。
  其余失败都来自设计上不支持的功能：权限位、属主、多用户、符号链接、硬链接、FIFO 和设备文件。

NFSv3（Linux 6.8 内核客户端，`vers=3,proto=tcp,nolock`）：

- `posix_check.py` 30 项全部通过（只有符号链接、硬链接按设计不支持）；
- 5 MB 文件经 NFS 写入后，在 NFS、SMB 和网页下载的校验值一致；SMB 写入的文件约 2 秒内在 NFS 可见；
- 网关重启前打开的读、写文件句柄在重启后继续可用；
- 只读资料库不能写；一个 uid 不能读别的用户的目录；没有对应用户的 uid 只看到空目录。

Samba VFS 模块（Samba 4.19.5，Ubuntu 24.04）：

- smbtorture（`--target=samba3`）16 个 SMB2 套件：connect、tcon、mkdir、create、read、rw、dir、
  rename、getinfo、setinfo、lock、sharemode、delete-on-close-perms、compound、oplock、lease。
  同一 smbd、同样配置下，与本地磁盘共享相比失败项相同（各 33 项），都来自不支持的功能
  （扩展属性、数据流、ACL、DOS 属性、配额）或 Samba 自己标为已知失败的测试。
  只有 lock.granted 在本地磁盘失败（只适用于 Windows 2008），vfs 失败的 lease.timeout-disconnect
  是上一次运行留下文件导致的，在本地磁盘连续运行两次也失败；
- 吞吐量（同一台机器，smbclient，200 MB，5 次）：写入 vfs 942–1106 MB/s，FUSE 528–948 MB/s；
  读取已提交文件 vfs 534–642 MB/s，FUSE 316–521 MB/s。vfs 不低于 FUSE；
- smbclient 读写、建目录、改名、删除；20 MB 文件读回校验值一致；vfs 写入的文件在 FUSE 共享读出一致，反之也一致；
- 客户端设的修改时间在提交后保留；
- 网关镜像（默认 vfs 和 `fuse` 两种后端）启动后读写正常，vfs 写入的文件重启后用 fuse 读出一致。

还没有测试：vfs 后端在 seafgwd 重启时的重连、多个用户同时用 vfs 后端、只读资料库经 vfs 后端写入、
Seafile 专业版的文件锁、14.0、Windows 和 macOS 客户端（含 macOS NFS）、
seaf-cli 一致性、NFS 源端口过滤（测试网络会改写源端口）。

## 设计

设计方案见 [docs/design.md](docs/design.md)。

## 目录

| 目录 | 内容 | 许可证 |
| --- | --- | --- |
| `crates/` | Rust 核心库 libseafgw、FUSE 和 NFS 适配、守护进程 seafgwd | AGPL-3.0-or-later |
| `third_party/zerofs_nfsserve/` | NFSv3 服务器库（有少量改动） | BSD-3-Clause 和 AGPL-3.0 |
| `adapters/` | Samba VFS 模块、NFS-Ganesha FSAL | GPL-3.0-or-later |
| `seahub-plugin/` | seahub 代签令牌插件（Django 应用） | Apache-2.0 |
| `tests/` | 协议对照测试、端到端测试 | AGPL-3.0-or-later |

## 许可证

除非文件或目录另有说明，本仓库使用 GNU AGPL 3.0 或更高版本（见 `LICENSE`）。
其他许可证全文在 `LICENSES/` 目录中。
