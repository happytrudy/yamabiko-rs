# yamabiko-rs

面向 Linux 和 Windows 的非官方 Yamabiko 命令行代理。默认在 `127.0.0.1:1080` 同时提供 SOCKS5 TCP CONNECT、UDP ASSOCIATE、HTTP 代理和 HTTPS CONNECT，无需管理员权限。程序只为显式使用代理的应用转发流量，不改变系统路由、DNS 或代理设置。

## 快速启动

Windows x64 请从 [Releases](https://github.com/happytrudy/yamabiko-rs/releases) 下载 `yamabiko-rs-x86_64-pc-windows-msvc.exe`、`SHA256SUMS` 和示例配置文件。在 PowerShell 中核对 SHA256 值，将示例配置另存为 `yamabiko.toml`，填写节点地址和密码后运行以下命令。

```powershell
Get-FileHash .\yamabiko-rs-x86_64-pc-windows-msvc.exe -Algorithm SHA256
.\yamabiko-rs-x86_64-pc-windows-msvc.exe -config .\yamabiko.toml -check
.\yamabiko-rs-x86_64-pc-windows-msvc.exe -config .\yamabiko.toml -v
```

Linux 用户从 [Releases](https://github.com/happytrudy/yamabiko-rs/releases) 下载对应架构的 Linux musl 文件和 `SHA256SUMS`。下例使用 x86_64，ARM64 对应 `aarch64`。在 Bash 中运行以下命令，先将示例配置中的 `server.example:15300` 改成自己的服务器地址。

```bash
sha256sum --ignore-missing -c SHA256SUMS
install -m 755 yamabiko-rs-x86_64-unknown-linux-musl ./yamabiko-rs
cp -n yamabiko.example.toml yamabiko.toml
chmod 600 yamabiko.toml
```

```bash
read -rs -p 'TSUBASA_PASSWORD ' TSUBASA_PASSWORD
export TSUBASA_PASSWORD
./yamabiko-rs -config yamabiko.toml -check
./yamabiko-rs -config yamabiko.toml -v
```

也可以将一条完整的 `tsubasa://` 分享链接保存在权限为 600 的 `node.txt` 中，或用 `-config -` 从标准输入读取配置，读到 EOF 后启动。链接包含密码时无需再设置环境变量。

```bash
./yamabiko-rs -config node.txt
```

Linux 下按 Ctrl+C 或发送 SIGTERM 停止。在另一个终端中用以下命令测试两种代理。

```bash
curl --proxy socks5h://127.0.0.1:1080 https://example.com/
curl --proxy http://127.0.0.1:1080 https://example.com/
```

## 参数和配置

兼容 [Yamabiko 代理模式](https://github.com/AFK-in-RL/yamabiko/blob/main/docs/settings.md#the-proxy) 的常用配置和单横线参数，也支持双横线。省略 `-config` 时优先读当前目录的 `yamabiko.toml`，Linux 下再查找 `/etc/tsubasa/yamabiko.toml`。未知 TOML 键会报错。

| 参数 | 用途 |
| --- | --- |
| `-config FILE` | 指定 TOML 或单条链接文件 |
| `-check` | 仅检查配置，不连接服务器或占用端口 |
| `-v` | 显示传输、路径数、FEC、原生流协商状态及运行指标 |
| `-control ADDRESS` | 覆盖本地只读 HTTP 控制地址，`-control=` 关闭 |
| `-hop DURATION` | 覆盖会话轮换间隔，`-hop 0` 关闭 |
| `-version` | 打印程序版本和协议版本 |
| `-help` | 显示命令行用法 |

额外支持直接传入服务器并用 `TSUBASA_PASSWORD` 提供密码。下例的 `-listen` 是 `-socks-listen` 的别名，指定本地 TCP 混合代理端口。

```bash
./yamabiko-rs -server server.example:15300 -listen 127.0.0.1:1080 -paths 2 -fec
```

`-server` 和 `-config` 二选一。命令行 `-paths`、`-fec`、`-fec=false`、`-transport`、`-socks-listen` 覆盖文件值。完整的起步配置见 [yamabiko.example.toml](yamabiko.example.toml)。

* `server`、`exits = ["home=host:15300"]`、`nodes = ["tsubasa://...#home"]` 三选一。多节点可设置 `active = "home"`，默认取第一项，每次运行使用一个节点。链接内密码优先，其次是 `TSUBASA_PASSWORD`，再次是文件中的 `password`。
* `mode = "proxy"`。只允许本机回环地址 `127.0.0.1`，服务无认证。端口不可用会报错退出。请在可信的本机用户环境中使用。
* `paths` 默认为 1，Rust 核心最多支持 8 条 UDP 路径。`[fec]` 支持 `enabled`、`gen`、`min`、`target`、`harq`。FEC 默认关闭，示例中显式开启。
* `server` 和 `exits` 使用 `transport`（默认 `udp`，也支持 `auto` 和 `tcp`）、`look`、`look-name` 和 `[obfs]`。`nodes` 从各自的分享链接读取这些参数。支持 `server-ports`、`keepalive`、`reorder`、`renew-flows`、`verbose` 和 `[apps]` 中的 `smart-dns`（备用网络栈的 IPv4 DNS）。
* TCP 代理遵循上游全局模式，本地和私网目标可能直连。使用 `socks5h` 可将域名交给代理。服务端支持原生流时，公网域名随流请求发送。暂不提供 TUN、Mesh、FakeTCP、管理面板或自动切换节点。

## 会话轮换和本地状态

以下两项写在 TOML 顶层，放在 `[fec]` 等表之前。

```toml
control = "unix:yamabiko.sock"
hop = "10m"
```

* `hop` 让有流量的会话定期重新握手。间隔会随机浮动约 30%，到期后优先等两秒空闲，持续传输时最多再等一个间隔。核心先建立新连接，同一服务端继续支持原生流时复用已有流。最短间隔为 1 秒，`"0"` 关闭。省略时，启用 `look` 的节点默认 15 分钟，其他节点默认关闭。分享链接中的跳端口范围单独处理。
* `control` 默认关闭。Unix 套接字的相对路径以配置文件目录为准，标准输入使用当前工作目录。权限为 0600，正常退出时清理。启动时如果遇到当前用户的残留套接字，程序会探测两次。仅在两次连接都被拒绝且设备号和 inode 未变时清理并重新绑定。正在使用的套接字、普通文件和符号链接会保留。无法确认或绑定失败时打印 `WARN` 并继续代理。也可指定 `"127.0.0.1:9301"`，允许本机其他用户读取状态。Windows 请使用回环 TCP 地址。
* 支持只读 GET 接口 `/`、`/status`、`/status?brief=1`、`/metrics`、`/healthz` 和 `/v1/about`。暂不支持面板写入配置或切换节点。

```bash
curl --unix-socket ./yamabiko.sock http://localhost/status
```

测速时用 `-v` 查看每秒隧道吞吐、RTT、丢包以及累计恢复和超时计数。Linux 有可用的 procfs 时，`busy_thread` 表示进程最忙线程的单核占用率，`system_udp_rcvbuf_errors` 是当前网络命名空间内所有应用的 UDP 接收缓冲区丢包增量。可分别用 `-hop 0` 或 `-fec=false` 做单变量对照。Linux musl 构建使用 mimalloc。

## SOCKS5 UDP

在支持 SOCKS5 UDP ASSOCIATE 的应用中选择 SOCKS5，地址填 `127.0.0.1:1080`。客户端通过该端口建立 TCP 控制连接，从握手响应读取本机临时 UDP 端口，并在转发期间保持控制连接。无需另开固定 UDP 监听端口。上面的 curl 命令只测试 TCP。

* 需要上游服务端支持原生流和数据报。使用 `transport = "udp"` 或协商到 UDP 的 `auto`。可用 `-v` 确认 `native streams=true`。未协商出原生流时，UDP ASSOCIATE 返回 `0x07`。Rust 核心没有单独暴露对端的数据报能力，较旧的服务端可能允许关联但无法回包。
* 每个关联可同时访问多个 IPv4、IPv6 或域名目标。回环地址和 `localhost` 直接在本机转发，其余 UDP 目标（含私网）走隧道，域名由服务端解析。DNS 应用需要主动使用 SOCKS5 UDP，系统 DNS 保持原样。
* 仅接收来自控制连接对端 IP 和指定源端口的数据。源端口为 0 时，首个有效数据包确定端口。丢弃非零 `FRAG` 的分片。单包大小受协商的传输能力限制。
* 最多 128 个关联，每个最多 64 个目标，进程总计最多 1024 个目标。双向空闲 120 秒的目标在下一次清理时释放，每 5 秒检查一次。关闭 TCP 控制连接会释放关联内的所有目标和临时端口。

## 构建和验证

```bash
git clone --recurse-submodules https://github.com/happytrudy/yamabiko-rs.git
cd yamabiko-rs
sudo apt-get install build-essential musl-tools cmake
rustup target add x86_64-unknown-linux-musl
cargo test --release --locked --target x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
```

ARM64 Linux 原生构建时将目标改为 `aarch64-unknown-linux-musl`。Windows 可在安装 Visual Studio C++ Build Tools、CMake 和 Rust 后运行 `cargo build --release --locked`。格式化本仓库代码用 `rustfmt --edition 2021 --config skip_children=true src/*.rs`，避免格式化引用的上游模块。

可选互通测试需要 Go 和 Python 3。测试在本机启动上游互通服务器，使用其网络接口上的临时 TCP 和 UDP 端口，验证两种 TCP 代理各 256 KiB 的双向传输和半关闭，以及 UDP 隧道的模拟 DNS 问答、连续数据报、多目标转发、来源限制、回收和无原生流时的错误响应。Linux 还验证控制接口、套接字权限和会话轮换前后同一连接的收发。请在隔离的测试环境中运行。

```bash
(cd yamabiko-slugger/third_party/tsubasa && go build -mod=readonly -o ../../../target/interopserver ./tools/interopserver)
python3 interop.py target/x86_64-unknown-linux-musl/release/yamabiko-rs
```

## 实现与更新

`yamabiko-slugger` 是固定提交的 Git 子模块。Cargo 依赖其 `windows/crates/tsubasa-core`，并通过 Rust 模块路径复用 `yamabiko-daemon` 的代理和用户态网络栈。上游分支变化不会自动更新当前构建。初次拉取遗漏子模块时执行 `git submodule update --init`。

`src/proxy.rs` 使用 Tokio 监听混合端口，复用上游 HTTP 解析、TCP 路由和双向转发。`src/udp.rs` 为每个远端目标复用一个 `udp:host:port` 流，通过 `send_datagram` 和 `read_datagram` 保留数据报边界。TCP 直连使用 `copy_bidirectional`，隧道通过 `open_stream` 获取 `TsubasaStream`，使用其异步读写和 `close_write` 双向转发。首次需要备用 TCP 或 DNS 时才创建 smoltcp 网络栈，避免纯原生流连接承担额外的 5 ms 定时轮询。

升级时在子模块中检出选定的提交，检查上游 API、许可和依赖变化，重新生成所需的锁文件变更并测试。将子模块指针与 `Cargo.lock` 一起提交。

## 手动发布

仓库所有者在 [Actions → Linux musl and Windows Release](https://github.com/happytrudy/yamabiko-rs/actions/workflows/release.yml) 选择 `main`，点击 **Run workflow** 并填写新版本号，例如 `v1.2.3` 或 `1.2.3`。输入会同时用于 Git 标签、Release 标题和二进制的 `-version`。工作流在 Linux x86_64、Linux ARM64 和 Windows x64 原生运行器上测试并构建，检查 Linux musl 静态链接。三个任务全部成功后，发布两个 Linux 二进制文件、Windows x64 MSVC 可执行文件、覆盖三个文件的 `SHA256SUMS`、配置示例和许可文件。已存在的标签不会被覆盖。

## 许可

遵循 [PolyForm Noncommercial 1.0.0](LICENSE)，限非商业用途。保留上游 [NOTICE](NOTICE) 及 [第三方声明](THIRD_PARTY_NOTICES.md)。本项目独立于 [theslugger/yamabiko-slugger](https://github.com/theslugger/yamabiko-slugger) 和 AFK-in-RL。
