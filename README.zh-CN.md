# ssh2socks

[English](README.md) | 简体中文

基于 `~/.ssh/config` 的 SSH 隧道桌面小工具：一键开 SOCKS5 代理（`ssh -D`）、本地端口转发（`ssh -L`）、远程端口转发（`ssh -R`），并可视化管理 SSH 配置和密钥。
Rust + Tauri v2 实现，安装包/可执行文件只有几 MB，支持 Windows、macOS、Linux。

## 功能

- 从 `~/.ssh/config` 读取主机（支持 `Include`，可搜索）
- 四种隧道类型：
  - **SOCKS5 代理**：本机开一个 SOCKS5 代理，流量经服务器出去
  - **HTTP 代理**：同上，但对外是 HTTP 代理（支持 `CONNECT` 和普通 `http://` 请求），给不支持 SOCKS 的程序用。程序监听你填的端口，再转给它在内部端口上启动的 `ssh -D` SOCKS5 代理
  - **本地转发**：把服务器上（或服务器所在局域网里）的端口映射到本机 `127.0.0.1:端口`
  - **远程转发**：把本机端口发布到服务器 `0.0.0.0:端口`，对外提供访问
  - 两种转发都有「打开」按钮，可以直接在浏览器里打开对应的 http 地址
- 首次连接新服务器时自动信任其主机密钥（`StrictHostKeyChecking=accept-new`），不再卡在 yes/no 确认；已记录的密钥如果变了仍会拒绝，并提示处理方法
- 跳板机同样适用：命令行上的选项不会传给 ProxyJump / ProxyCommand 启动的 ssh，所以连接前会先在 known_hosts 里查每个跳板机，新的跳板机会用 accept-new 单独连一次来记录密钥。启动时还会在 `~/.ssh/config` 的 `Host *` 下加上 `StrictHostKeyChecking accept-new`（没有 `Host *` 就在文件末尾新建）；已经配成 `ask` 以外的值（如 `yes`、`no`）则保持不动
- 一键启动 / 停止、全部启动 / 全部停止
- 断线自动重连（1s → 30s 指数退避），`ServerAliveInterval` 保活
- 电脑从睡眠中唤醒、或换了网络（本机地址变化）时立即重连，不必等保活超时；断网后网络恢复时，正在等待重试的隧道立即重连，仍然连着的连接不受影响
- **自动启动**：每条隧道可以设置「启动本程序时自动连接」；右上角（或托盘菜单）的「开机时启动」让程序登录后在托盘中启动。只会运行一个实例，再次打开程序会显示已运行的窗口
- **使用 SOCKS 代理**（「使用…」按钮）：
  - 一键设为系统代理。会先保存原来的设置，停止隧道、退出程序时自动恢复；程序崩溃的话下次启动时恢复。期间被别人改过的设置保持不动
  - Windows：WinINet 设置（`socks=127.0.0.1:端口`，Edge、Chrome 和大多数程序会使用）；macOS：所有已启用网络服务的 SOCKS 代理（`networksetup`）；Linux：GNOME 系桌面（`gsettings`）
  - 一键复制 bash / zsh、PowerShell、cmd、git、curl 的代理设置（`socks5h://`，域名也在服务器端解析）
  - HTTP 代理也有这个按钮，给出 `http://127.0.0.1:端口` 的设置（`http_proxy` / `https_proxy`）；设为系统代理只支持 SOCKS 隧道
- 连通性探测，每 30 秒一次：
  - SOCKS、HTTP 代理：通过代理访问探测地址。`http://` 地址会完整发起一次 HTTP 请求；`https://` 地址只要 SOCKS CONNECT 成功就算连通（不做 TLS 握手）
  - 本地转发：检查转发出去的连接会不会被立即断开（服务器连不上目标时会断开）
  - 远程转发：先确认本机服务在运行，再从本机访问 `服务器:端口`
- 报错及时可见：日志每行都带时间；列表里直接显示最近一次错误；连接超过 10 秒还没建立就在日志里提示，超过 45 秒则放弃这次尝试并自动重连
- 显示连接卡在哪一步：日志会写明当前阶段（TCP 连接、SSH 版本交换、密钥交换、登录、经跳板机连接目标）、正在等哪台主机（跳板机还是服务器）以及可能原因；连接失败时也会记录断开前进行到哪一步，并记录 ssh 版本
- **SSH 配置管理**（「SSH 配置」页）：
  - 可视化查看、添加、编辑、删除 `~/.ssh/config` 里的主机（别名、地址、用户、端口、密钥）
  - 连接方式可选直连、跳板机（`ProxyJump`）或 `ProxyCommand`，附带经跳板机、SOCKS5 代理、HTTP 代理、ncat 等常用模板
  - 只改动被编辑主机的这几项，注释、其它选项、`Include`/`Match` 和换行风格都原样保留；每次保存前备份为 `config.ssh2socks.bak`
  - 新增的主机追加到文件末尾，但放在末尾的 `Host *` / `Match all` 之前（ssh 取第一个出现的值，放在 `Host *` 之后会被它覆盖同名选项）
  - 「测试连接」一键验证主机能否免密登录；也可以用系统编辑器直接打开配置文件
- **密钥管理**（「密钥」页）：
  - 列出 `~/.ssh/*.pub`，显示类型、SHA256 指纹、注释，一键查看和复制公钥
  - 生成密钥对：Ed25519 或 RSA（2048 / 3072 / 4096），自定义文件名和注释，可选口令；不依赖系统的 `ssh-keygen`
  - 导入已有密钥对：选择文件或直接粘贴，支持 OpenSSH 格式和 RSA PEM（PKCS#1 / PKCS#8），带口令的私钥需要输入口令
  - 导入前逐项校验并显示结果：解析私钥 → 用口令解密 → 公私钥配对 → 私钥签名、公钥验签 → 公钥加密、私钥解密（RSA 用 OAEP，Ed25519 换算成 X25519 后做密钥交换）
  - 去重：文件名已存在，或同一把密钥（指纹相同）已经以别的名字存在时，拒绝保存；已有文件永远不会被覆盖
  - 私钥以 `600` 权限保存（Linux / macOS）
- 中英文界面：包括报错、日志和托盘菜单。默认英文，可随时用右上角「EN / 中」按钮切换
- 明暗主题：跟随系统，或用右上角主题按钮（◐ / ☀ / ☾）固定为浅色或深色。两项选择都会被记住
- 系统托盘常驻，关闭窗口不会断开隧道
- 每条隧道的 ssh 放在独立的 Job Object（Windows）或进程组（Linux / macOS）中，停止或重试隧道时连同 `ProxyJump` / `ProxyCommand` 辅助进程一起结束，退出时清理全部子进程
- 程序本身被强制结束或崩溃时：Windows 由 Job Object 保证 ssh 一并结束；Linux / macOS 把 `SIGTERM` / `SIGINT` / `SIGHUP` 当作“退出”处理，并在下次启动时清理残留的 ssh。只有 pid、精确启动时间、进程名和本次开机都与记录一致时才会结束该进程，pid 被其他程序复用时绝不会误杀

## 终端界面（TUI）

同一个可执行文件也能在终端里管理隧道，不需要桌面环境：

```bash
ssh2socks tui        # 终端界面
ssh2socks --help
```

- 列表显示每条隧道的状态、转发内容和探测结果，下方是所选隧道的日志
- `↑↓` 选择，`Enter` 启动 / 停止，`S` / `X` 全部启动 / 全部停止，`a` 新建，`e` 编辑，`d` 删除，`p` 设为系统代理，`PgUp` / `PgDn` 翻日志，`l` 切换语言，`q` 退出
- 与窗口共用同一份 `tunnels.json`，自动重连、睡眠唤醒 / 换网重连、跳板机密钥、`Host *` 的 `accept-new`、残留 ssh 清理等行为完全一致
- 窗口和终端界面管理的是同一批隧道，同一时间只能运行其中一个；退出终端界面（或关闭终端、`kill`）会停止全部隧道
- SSH 配置和密钥的管理仍然只在窗口里
- Linux 上这个文件仍然链接了 `libwebkit2gtk-4.1` 等库：没有图形界面的机器不需要显示器，但要装上这些库
- Windows：正式版是图形程序，`ssh2socks tui` 会另开一个控制台窗口。想留在当前终端里，或者通过 SSH 登录使用（那里开不了窗口），请运行安装目录下的 `ssh2socks-tui`；便携版用 `cmd /c "ssh2socks.exe tui --here"`
- macOS：可执行文件在应用包里，`/Applications/ssh2socks.app/Contents/MacOS/ssh2socks tui`

## 运行要求

- 系统自带 OpenSSH 客户端（`ssh` 在 PATH 中）；Windows 10/11 默认已安装
- 使用**密钥免密登录**（以 `BatchMode=yes` 运行，不会弹出密码输入）；带口令的密钥请先用 `ssh-add` 加入 ssh-agent
- Windows：需要 WebView2 运行时（Win11 自带；安装包会自动下载）
- Linux：需要 `libwebkit2gtk-4.1`、`libayatana-appindicator3`（deb/rpm 包会自动拉依赖）

## 下载

在 [Actions](../../actions) 的每次构建里下载 artifacts，或在 [Releases](../../releases) 下载正式版本：

| 平台 | 文件 |
| --- | --- |
| Windows | `*_x64-setup.exe`（NSIS 安装包）、`*.msi`、`*_portable.exe`（免安装单文件） |
| macOS | `*_universal.dmg`、`*_macos_universal.app.zip`（Intel + Apple Silicon） |
| Linux（x64 和 arm64） | `*.AppImage`、`*.deb`、`*.rpm`、`*_linux_x64` / `*_linux_arm64`（裸二进制） |

> macOS 包未经公证。首次打开请右键 → 打开，或执行 `xattr -cr /Applications/ssh2socks.app`。

## 远程转发注意事项

sshd 默认只允许远程转发监听服务器的 `127.0.0.1`。要让外网访问到，需要在服务器的 `/etc/ssh/sshd_config` 里设置：

```
GatewayPorts clientspecified   # 或 yes
```

改完重启 sshd，并确认服务器防火墙或云安全组已放行对应端口。

## 配置文件

与旧版 Python 实现兼容，位于：

- Linux：`~/.config/ssh2socks/tunnels.json`
- macOS：`~/Library/Application Support/ssh2socks/tunnels.json`
- Windows：`%APPDATA%\ssh2socks\tunnels.json`

语言和主题保存在同一目录的 `settings.json` 中。系统代理指向某条隧道期间，原来的设置保存在同目录的 `sysproxy.json` 中。

## 本地构建

需要 Rust（stable）、Node.js 20+，以及 [Tauri 的系统依赖](https://v2.tauri.app/start/prerequisites/)。

```bash
npm ci
npx tauri dev      # 开发运行
npx tauri build    # 打包，产物在 src-tauri/target/release/bundle/
```

测试与检查：

```bash
cd src-tauri
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## CI / 发布

`.github/workflows/ci.yml`：

- 每次推送 / PR：fmt + clippy + 测试，然后在 Windows、macOS、Linux 上构建并上传产物
- 推送 `v*` 标签（如 `git tag v0.6.0 && git push origin v0.6.0`）：额外创建 GitHub Release 并附上全部安装包

## 许可证

Apache-2.0
