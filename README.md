# seafgw

seafgw 是 Seafile 的多协议读写网关。它在一台 Linux 网关机上运行，
通过 Seafile 的 HTTP 同步协议读写资料库，并对外提供 SMB（以后加 NFS 和 WebDAV）。
Windows、macOS、Linux 用系统自带的客户端挂载，客户机不需要安装软件。

状态：开发中（MVP）。本仓库还不能用于生产。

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
