# seafgw

seafgw 是 Seafile 的多协议读写网关。它在一台 Linux 网关机上运行，
通过 Seafile 的 HTTP 同步协议读写资料库，并对外提供 SMB（以后加 NFS 和 WebDAV）。
Windows、macOS、Linux 用系统自带的客户端挂载，客户机不需要安装软件。

状态：开发中（MVP）。本仓库还不能用于生产。

## 工作方式

1. 用户用 SMB 连接网关的共享 `seafile`。
2. Samba 在连接前运行 `seafgwctl mount <用户>`。
3. seafgwd 向 seahub 插件申请这个用户的设备令牌（网关用 TLS 客户端证书证明身份），
   再把用户能看到的非加密资料库挂载到 `/srv/seafgw/<用户>`（FUSE）。
4. 读文件时按块下载并缓存。写入的文件在关闭后成批上传，一批生成一次提交
   （安静 2 秒，最多 10 秒，最多 500 个改动）。
5. 服务器上 head 已变时，服务器自动合并；同一文件两边都改时，生成冲突副本。
6. 用户在网页“已连接设备”里删除 `seafgw@<网关名>` 后，网关在一个检查周期内断开该用户。

## 快速试用

需要 Docker（带 compose 插件）和能用 FUSE 的 Linux 主机。

```sh
cd deploy/demo
./demo.sh up
smbclient //127.0.0.1/seafile -p 1445 -U alice%demo-alice-smb -c ls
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

还没有测试：Seafile 专业版的文件锁、14.0、Windows 和 macOS 客户端、pjdfstest、seaf-cli 一致性。

## 设计

设计方案见 [docs/design.md](docs/design.md)。

## 目录

| 目录 | 内容 | 许可证 |
| --- | --- | --- |
| `crates/` | Rust 核心库 libseafgw、FUSE 适配、守护进程 seafgwd | AGPL-3.0-or-later |
| `adapters/` | Samba VFS 模块、NFS-Ganesha FSAL | GPL-3.0-or-later |
| `seahub-plugin/` | seahub 代签令牌插件（Django 应用） | Apache-2.0 |
| `tests/` | 协议对照测试、端到端测试 | AGPL-3.0-or-later |

## 许可证

除非文件或目录另有说明，本仓库使用 GNU AGPL 3.0 或更高版本（见 `LICENSE`）。
其他许可证全文在 `LICENSES/` 目录中。
