# wrt-proxy

本文件适用于整个仓库。`wrt-proxy` 在 OpenWrt 的 SSH 终端按需启动面板，也作为 CLI 和常驻服务运行。用户说明见 [README.md](README.md)。

## 代码边界

- `src/main.rs` 区分交互 TUI 与显式 CLI。路由器命令由 [Rust CLI](src/core/cli.rs) 和 `src/core/` 执行，并调用 Mihomo、ubus、nft 等系统工具。面板通过 `src/backend.rs` 启动同版本可执行文件，关键页面使用 `tui-api v1`，更多页使用 `src/commands.rs` 登记的 CLI 命令。
- 发布包只包含 `wrt-proxy` 和 `SHA256SUMS`。保留现有 CLI、配置、状态文件、锁和回退行为。
- 重构内部接口时，在同一个提交里迁完所有调用方并删掉旧接口，不留转发层或新旧并存的字段。CLI 命令、配置、状态文件和旧布局迁移是对外约定，按上一条保留兼容。
- 旧名 `asus-proxy` 只留在这些地方：`scripts/install-release.sh` 描述旧布局的常量、安装器测试的旧布局夹具、按字节识别的 `src/core/setup/mihomo-lite.v1.init`，以及 `tests/core_cli.rs` 里两个旧标记夹具。其他新代码和文档都用 `wrt-proxy`。
- 写操作和显示完整订阅 URL 需要确认。订阅地址和导入统计以单行 stdin 提交。表单仅显示掩码，错误和调试输出隐藏敏感内容。
- `src/app.rs` 管理页面状态和操作确认。`src/terminal.rs` 处理按键、进程结果和终端恢复。`src/view.rs` 负责页面布局与绘制。页面和读取状态由 `App` 持有，后端请求完成后由事件循环提交结果。
- 进入页面、按 `R` 或写操作完成时刷新。空闲时阻塞等待事件。切换页面时取消过时的读取，保留写操作的完成和回退流程。退出请求发生在写操作期间时，等待写操作及可能的回退完成后退出。
- 后端失败时显示诊断并允许退出。验证正常退出和信号退出会恢复终端。面板展示脱敏节点名称，节点写操作使用列表快照与序号。
- 测试和文档里的地址用 RFC 5737 文档地址（`192.0.2.0/24` 等）、`example.test` 之类的保留域名，或通用私网地址。不写真实的家庭地址、工作单位的域名和凭据。

## 验证与发布

从仓库根目录运行下列检查。CI（`.github/workflows/ci.yml`）在 Linux 上运行其中的三条 cargo 命令和 `scripts/tests`，其余检查只在本地运行。

- 改 Rust 或命令接口时，运行 `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings` 和 `cargo test --locked -- --test-threads=2`。交互回归使用 `tests/cli.rs` 的真实 PTY，覆盖 80×24 和 36×10 两种终端。PTY 用例在机器繁忙时可能超时，先单独重跑该用例，再判断是不是改动引起的。在 macOS 上开发时，再用 `rustup target add x86_64-unknown-linux-gnu` 和 `cargo clippy --all-targets --locked --target x86_64-unknown-linux-gnu -- -D warnings` 检查一遍：libc 的部分函数签名在 Linux 上不同，CI 会因此失败。
- 改 `scripts/` 时，运行 `python3 -B -m unittest discover -s scripts/tests`。测试在本地模拟的路由器根目录里运行安装器，覆盖迁移、回退、断电重跑和清理旧名。
- 改依赖、编译配置、测试夹具或发布体积时，保留 `Cargo.lock`，再运行 `sh scripts/build-release.sh`。它需要 `sh scripts/setup-build.sh` 准备的工具，检查 ARMv7 二进制不超过 2 MiB、发布包不超过 1 MiB，产物是 `target/wrt-proxy-release.tar.gz`。超出 1 MiB 时先缩减体积，不放宽上限。报告二进制和发布包的字节数。
- 改响应时间、资源占用或后台任务时，先在本机用 `python3 -B scripts/bench_panel.py --binary base=<旧版> --binary new=<新版>` 交替对比两个 release 二进制。再用 `python3 -B scripts/bench_router.py --target <SSH 目标> --binary base=<ARMv7 旧版> --binary new=<ARMv7 新版>` 做真机 A/B。路由器目标也可以放在环境变量 `WRT_PROXY_BENCH_TARGET`。脚本只写 `/tmp/wrt-proxy-bench`，可用内存低于 18 MiB 时放弃该轮。提交说明写真机数字，并对照 README「内存预算」里的验收门槛。
- 分别报告本机测试、ARMv7 构建和真机结果。没有运行的检查要写明。

## 提交

- 提交说明用中文，标题格式是 `<type>(<scope>): <摘要>`。提交前运行 `python3 -B scripts/check_commits.py <范围>`（例如 `origin/main..HEAD`），它检查标题格式、长度、正文换行和新增内容里的私有痕迹。CI 对每次推送和 PR 也运行它。允许的 type 和 scope 以脚本里的 `TYPES`、`SCOPES` 为准。
- scope 按改动所在的模块选。只改一个模块时必须写，跨多个模块时省略：
  - `cli`：`src/main.rs`、`src/core/cli*`、`src/commands*`
  - `tui`：`src/app*`、`src/view*`、`src/terminal*`、`src/backend*`
  - `network`：分流、DNS、Mihomo 配置、订阅和节点（`src/core/network*`、`subscription*`、`nodes*`、`setup*`）
  - `wecom`：`src/core/wecom*`
  - `usage`：`src/core/usage*`
  - `vpn`：`src/core/vpn_socks*`
  - `installer`：`scripts/install-release.sh`
  - `release`：`scripts/build-release.sh`、`scripts/setup-build.sh`、`Cargo.toml` 的编译配置
- 摘要写用户能看到的行为变化，不写实现手法。例如 `fix(network): 启用分流时等自动测速分组选到可用节点再判定连通性`。
- 正文先写原来的行为和问题，再写验证结果：测试数、ARMv7 二进制和发布包字节数、真机数字。没有运行的检查要写明。
- 一个提交只做一件事。行为改动和它的测试放在同一个提交里。
- 只在本机使用的私有正则（真实地址、主机名等）写在 `.git/info/private-patterns`，每行一个，不提交进仓库。
