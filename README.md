# lfs-http

OpenWrt / uhttpd 使用的**只读 Git LFS HTTP CGI 后端**。

- 无 Web UI、无数据库、无常驻管理进程
- 由 uhttpd 按 CGI 方式启动
- 直接从本地 Git 仓库读取 LFS 对象，适合局域网或校园网共享
- 只允许下载，不支持上传、锁定和删除

## 工作方式

请求流程：

```text
HTTP client
  -> uhttpd (CGI)
  -> lfs-http
  -> /srv/git/repositories/<repo>.git/lfs/objects/<aa>/<bb>/<oid>
```

Git LFS 对象路径与 `git-lfs-transfer` 使用的目录结构一致：

```text
<srv>/<repo>.git/
├── git-daemon-export-ok       # 只有带此标记的仓库可通过 HTTP 读取
└── lfs/objects/
    └── <oid[0..2]>/<oid[2..4]>/<oid>
```

仓库根目录默认固定为 `/srv/git/repositories`，可在 `src/main.rs` 的 `REPO_ROOT` 修改。部署时也可以把实际的仓库目录挂载或链接到该路径。

## 接口

支持两种路径形式：

```text
/cgi-bin/lfs/<repo>.git/objects/batch
/cgi-bin/lfs/<repo>.git/objects/<oid>
```

以及 Git LFS 默认的仓库内路径：

```text
/cgi-bin/git/<repo>.git/info/lfs/objects/batch
/cgi-bin/git/<repo>.git/info/lfs/objects/<oid>
```

支持的方法：

| 方法 | 对象 | 行为 |
|---|---|---|
| `POST` | `/objects/batch` | 只接受 `operation=download` |
| `GET` | `/objects/<oid>` | 流式下载 LFS 对象 |
| `HEAD` | `/objects/<oid>` | 返回对象长度 |

`operation=upload` 返回 `403`。缺少对象时，Batch 响应会为对应对象返回 `404` 错误，不会把不存在的对象伪装成可下载链接。

服务依赖 CGI 环境变量：

- `REQUEST_METHOD`
- `PATH_INFO`
- `SCRIPT_NAME`
- `HTTP_HOST`，或 `SERVER_NAME` + `SERVER_PORT`
- `HTTPS`（非空且不是 `off`/`0` 时生成 `https` 链接）
- `CONTENT_LENGTH`（读取 Batch 请求体）

## 安全与权限

- 只读取带 `git-daemon-export-ok` 标记的仓库
- 拒绝路径穿越和非法仓库组件
- OID 必须是 64 位十六进制字符串
- 对仓库路径和 LFS 对象路径执行 canonicalize 和根目录边界检查
- 只允许读取文件，不执行外部 Git 命令
- 请求体上限为 1 MiB
- 对象内容流式输出，不把整个对象读入内存

默认没有任何认证。它适用于私网或受控的共享环境，由外层网络边界控制访问。不要把它直接暴露给不受信任的互联网来源。

## 部署示例

编译静态 Linux 二进制（目标为 aarch64 musl 路由器）：

```bash
cargo fmt -- --check
cargo test --offline
cargo build --release --target aarch64-unknown-linux-musl
```

需要相应的 Rust `aarch64-unknown-linux-musl` target 和交叉链接器；也可以使用 OpenWrt 的 aarch64 musl 工具链。

将二进制放到可执行位置：

```bash
install -d /srv/lfs-http /www/cgi-bin
install -m 0755 target/aarch64-unknown-linux-musl/release/lfs-http /srv/lfs-http/lfs-http
```

创建 CGI 入口：

```sh
#!/bin/sh
exec /srv/lfs-http/lfs-http
```

例如保存为 `/www/cgi-bin/lfs` 并设置可执行权限。若同一端口还提供 `git-http-backend`，可在其 CGI 入口中把路径包含 `/info/lfs/` 的请求转交给 `/cgi-bin/lfs`。

uhttpd 需要启用 CGI：

```text
option cgi_prefix '/cgi-bin'
```

大文件下载时适当增加超时，例如：

```text
option script_timeout '3600'
option network_timeout '3600'
```

## 客户端使用

客户端需要安装并启用 Git LFS：

```bash
git lfs install
```

公开仓库示例：

```bash
git clone http://<router-address>:8080/cgi-bin/git/example.git
cd example
git lfs pull
```

如果客户端没有全局执行 `git lfs install`，可以在已克隆的仓库中执行：

```bash
git lfs install --local
git lfs pull
```

服务返回的下载链接沿用请求的协议、主机和 CGI 路径；反向代理或端口转发时，应确保 `HTTP_HOST` 和 `HTTPS` 与实际访问方式一致。

## 测试

```bash
cargo fmt -- --check
cargo test --offline
```

当前单元测试覆盖路径解析、`info/lfs` 路径、对象路径以及路径穿越和非法 OID 拒绝。

## 限制

- 只读：不支持 LFS upload、锁、删除和配额
- 没有 Range / 断点续传
- 每次请求通过 CGI 启动一次进程；高并发大文件下载需要配合 uhttpd 和系统资源评估
- 对象存储依赖本地文件系统；U 盘或仓库根目录不可用时，HTTP LFS 不可用
- 公开仓库控制依赖 `git-daemon-export-ok` 标记文件

## License

MIT License，见 [LICENSE](LICENSE)。
