# wrt-proxy

中文 | [English](README.en.md)

`wrt-proxy` 是 OpenWrt 上 Mihomo 的终端管理工具。它是一个 Rust 可执行文件，适合内存小的路由器。在 SSH 终端里直接运行会打开交互面板，带参数运行是命令行工具，脚本也可以调用。

本项目以公开代码为主，不承诺提供支持。程序界面只有中文。

## 它做什么

`wrt-proxy` 在路由器上管理 Mihomo，并负责透明代理需要的防火墙和 DNS 设置：

- **分流**。用 nftables 的 TProxy 把局域网的 IPv4 TCP 和 UDP 流量交给 Mihomo。局域网地址和国内 IPv4 地址直连，其他公网流量走订阅节点。dnsmasq 的上游改为 Mihomo 的 DNS。1500 个常用国内网站和 `.cn` 等顶级域名不经代理，用阿里和腾讯的加密 DNS 解析，通常得到国内地址并直连。配置里的 `nameserver-policy` 优先：写过的域名及其子域名不再加入，用了 `geosite:` 或 `rule-set:` 时整份名单都不加入。分流启用期间，LAN 到 WAN 的 IPv6 转发会被拦截。
- **订阅**。管理多个订阅，查看流量、到期时间和每台设备用掉的订阅流量。
- **节点**。切换节点和策略组，测速，按出口 IP 给节点评分。
- **诊断**。网络诊断，以及查询一个域名或 IP 命中了哪条分流规则。
- **运维**。企业微信告警和群聊控制，可选的内网 VPN 管理，内存监控。

## 特点

- **透明代理整个局域网**。局域网里的设备不需要任何设置。
- **体积和内存预算**。发布包不超过 1 MiB，二进制不超过 2 MiB，超出时打包失败。程序不用 tokio 等异步运行时，工作线程用固定大小的栈。程序里没有编译进 TLS 库，HTTPS 交给路由器上已有的 TLS 实现：默认调用 `openssl s_client`，也可以改用一个内嵌的小程序，它动态链接系统的 Mbed TLS。
- **手机竖屏也能用的 SSH 面板**。终端缩到 36 列 × 10 行时，面板改用紧凑布局。
- **企业微信运维**。告警卡片带按钮。在群里可以查询状态、切换订阅和节点、测速和评分。
- **分流命中查询**。输入域名或 IP，面板读取 Mihomo 当前的连接，显示命中的规则、经过的策略组和出口。
- **按设备统计流量**。采样器按设备、按天记录经订阅节点的字节数。
- **订阅事务**。订阅写操作之前先备份。操作失败时，程序恢复旧的订阅文件，用旧配置重启 Mihomo，并恢复手动选中的节点。

## 运行环境

- OpenWrt，ARMv7 CPU。发布版的编译目标是 `armv7-unknown-linux-musleabihf`。
- procd、dnsmasq、ubus、uci、`nft` 和支持 `ip rule` 的 `ip` 命令。
- 内核支持 nftables 的 `tproxy`。OpenWrt 上对应的软件包是 `kmod-nft-tproxy`。
- `curl` 和 `ca-bundle`，用来下载 Mihomo、国内 IPv4 清单和订阅。
- `openssl-util`。企业微信智能机器人和节点评分需要它。
- overlay 至少剩约 55 MiB。`wrt-proxy setup` 安装的 Mihomo 解压后是 56,098,942 字节。下载时 `/tmp` 还要放下约 20 MiB 的压缩包。

## 构建

构建在 macOS 上进行。`scripts/setup-build.sh` 只支持 Apple Silicon 和 Intel Mac。

1. 用 rustup 安装 Rust。准备 `python3` 和 `curl`。
2. 准备交叉编译工具。这个脚本可以重复运行。

   ```sh
   sh scripts/setup-build.sh
   ```

   脚本安装 Rust 的 `armv7-unknown-linux-musleabihf` 目标、Zig 0.17.1 和 zopfli 0.8.3。工具放在 `target/wrt-proxy-toolchain`，用环境变量 `WRT_PROXY_BUILD_TOOLS_DIR` 可以换位置。Zig 只编译 Mbed TLS 小程序（`build.rs`）。主程序用 Rust 自带的 musl 和 `rust-lld` 链接（`.cargo/config.toml`）。

3. 打包。

   ```sh
   sh scripts/build-release.sh
   ```

   产物是 `target/wrt-proxy-release.tar.gz`，里面只有 `wrt-proxy` 和 `SHA256SUMS`。脚本检查二进制是 32 位 ARM 静态 ELF，并且不超过 2 MiB。常规 gzip 包超过 1 MiB 时，脚本改用 zopfli 重新压缩。仍然超过 1 MiB 时，打包失败。

## 安装和升级

`scripts/install-release.sh` 在路由器上运行。它校验发布包的 SHA-256，运行新版的 `--self-check`，再原子地切换 `/usr/sbin/wrt-proxy` 链接。版本放在 `/usr/libexec/wrt-proxy/releases/`，只保留当前版本和一个回退版本。

先把发布包传到路由器上的一个目录。再把安装器从标准输入交给路由器的 `sh`。把 `root@192.0.2.1` 换成你的路由器：

```sh
router=root@192.0.2.1
dir=/tmp/wrt-proxy-upload
sha=$(shasum -a 256 target/wrt-proxy-release.tar.gz | cut -d ' ' -f 1)
ssh "$router" "mkdir -p $dir && cat > $dir/wrt-proxy-release.tar.gz" < target/wrt-proxy-release.tar.gz
ssh "$router" sh -s -- install "$dir" "$sha" < scripts/install-release.sh
```

安装器要三个参数：操作、上传目录和发布包的 SHA-256。上传目录里的发布包必须叫 `wrt-proxy-release.tar.gz`。升级用同样的命令。

切回上一个版本：

```sh
ssh "$router" sh -s -- rollback - - < scripts/install-release.sh
```

`rollback` 不读后两个参数，但参数必须是三个。回退后，如果企业微信服务在运行，安装器会重启它。

把 `install` 换成 `diagnose`，安装器只解包并运行新版的 `wrt-proxy diagnose`，不安装。

切换服务的途中 SSH 断开，切换仍会完成。安装器的全部步骤在 `main` 函数里，shell 读完整个脚本才开始执行。切换期间安装器忽略 HUP、INT、TERM 和 PIPE 信号，输出写入 `/tmp/wrt-proxy-switch.log`。

## 首次设置

在路由器的 SSH 终端运行：

```sh
wrt-proxy setup             # 安装 Mihomo、国内 IPv4 规则和服务脚本，首次运行提示粘贴订阅 URL
wrt-proxy check             # 检查 LAN 和 WAN 是否各有 IPv4 地址，并且网段不重叠
wrt-proxy start             # 启动 Mihomo，验证连通性，再启用分流和代理 DNS
wrt-proxy autostart enable  # 可选：开机自动启用分流
wrt-proxy                   # 打开面板
```

`setup` 可以重复运行，已有的订阅、配置和服务设置会保留。输入订阅 URL 时终端不回显。生成的配置要先通过 `mihomo -t` 检查，才会写入。

`setup` 下载两个文件，都按代码里固定的 SHA-256 校验：

- `mihomo-linux-armv7-v1.19.34.gz`，来自 [Mihomo v1.19.34 的官方发布](https://github.com/MetaCubeX/mihomo/releases/tag/v1.19.34)。
- `china.txt`，来自 [china-operator-ip 的国内 IPv4 清单快照](https://github.com/gaoyifan/china-operator-ip/blob/6814ee872bf9a2ef2a84ce4065595e5a60d65dcf/china.txt)。

路由器不能直接下载时，把这两个文件放进路由器上的同一个目录，再运行 `wrt-proxy setup --offline <目录>`。

`wrt-proxy setup --check` 只检查初始化状态。`wrt-proxy stop` 停止分流，并恢复启用分流前的 DNS 上游。启用分流时，DNS 上游的原值另存在 `/etc/wrt-proxy-dns.before`，重启后也能恢复。`wrt-proxy autostart disable` 创建 `/etc/wrt-proxy-autostart-off`，`/etc/init.d/wrt-proxy` 仍保持启用。开机时启动脚本看到这个文件，只运行 `wrt-proxy stop` 恢复 DNS，不启用分流，局域网直接上网。`wrt-proxy autostart enable` 删除这个文件。

### 国内默认值

默认配置面向中国大陆的网络：

- Mihomo 的 `default-nameserver` 和 `proxy-server-nameserver` 是 `223.5.5.5` 和 `119.29.29.29`。`nameserver` 是 `https://1.1.1.1/dns-query`，经 `PROXY` 组访问。见 `src/core/setup.json`。
- 诊断时直接查询的上游 DNS 是 `223.5.5.5`（`src/core/diagnostic.rs`）。
- 直连检查访问百度 `https://www.baidu.com/`。诊断、企业微信健康检查和策略组的 WAN 检查都用它（`src/core/diagnostic.rs`、`src/core/wecom/health.rs`、`src/core/nodes/group_health.rs`）。
- 代理连通性检查和 `PROXY` 组的健康检查访问 `https://www.gstatic.com/generate_204`。

在其他地区使用时，改这些文件后重新构建。

## 终端面板

在电脑或手机的 SSH 终端运行 `wrt-proxy`。

| 按键 | 作用 |
|---|---|
| `1` 到 `5`，或 `Tab` | 切换概览、节点、订阅、诊断和更多 |
| 方向键、`Enter`、`Esc` | 选择、确认、返回 |
| `R` | 刷新本页 |
| `Q` | 退出 |
| `?` | 查看本页快捷键 |

面板只在进入页面、按 `R` 和写操作完成时读取数据。空闲时它等待按键，不发查询。写操作和显示完整订阅 URL 之前都要确认。订阅地址只显示掩码。

不连路由器也可以在电脑上打开面板，数据来自模拟后端：

```sh
WRT_PROXY_MOCK_SCENARIO=normal cargo run --locked -- --backend "$PWD/tests/fixtures/mock-router"
```

可选的场景有 `normal`、`low-memory`、`vpn-offline`、`proxy-offline`、`dns-offline` 和 `wan-offline`。

## 命令行

`wrt-proxy --help` 列出全部子命令。常用的命令如下。

| 命令 | 作用 |
|---|---|
| `wrt-proxy status` | 查看分流、Mihomo、可用内存和内网 VPN 的状态 |
| `wrt-proxy diagnose` | 查看路由和 DNS 设置，并做网络、DNS 和 HTTPS 探测 |
| `wrt-proxy subscription list` | 列出订阅、更新时间、流量、到期时间和当前节点 |
| `wrt-proxy subscription add <名称>` | 添加备用订阅，URL 从隐藏输入读取 |
| `wrt-proxy subscription use <名称>` | 切换到已保存的订阅 |
| `wrt-proxy nodes` | 列出当前订阅的节点和延迟 |
| `wrt-proxy nodes select '<节点名>'` | 把 `PROXY` 组固定到一个节点 |
| `wrt-proxy nodes score` | 查询节点的出口 IP 并评分 |
| `wrt-proxy usage show --days 7` | 输出近 7 天按设备的订阅流量，格式是 JSON |
| `wrt-proxy memory` | 查看 Mihomo 的常驻内存和路由器的可用内存 |
| `wrt-proxy monitor start` | 每 5 分钟采样一次内存，写入日志 |

### 由 Rust 管理默认出口（可选）

升级程序不会自动接管。先用 `wrt-proxy nodes routing status` 查看开关、实际模式和最近一次故障转移结果。对使用 `primary` 订阅的默认 `PROXY` 自动测速组，可在分流运行时执行 `wrt-proxy nodes routing enable`。要恢复原来的 Mihomo 选路，执行 `wrt-proxy nodes routing disable`。**启停会重载 Mihomo，可能短暂中断连接。降级到不支持接管的版本前，先停用接管并确认出口正常。**

- `nodes select '<节点名>'` 仍然手动固定，`nodes auto` 则交还自动选择。手动固定时 Rust 不抢回出口。接管只改变默认组的运行配置，不替换内核、订阅地址、其他订阅分组或 VPN。
- 自动模式下，正常时不为更低延迟换线。每 90 秒检查当前出口，首次失败后复核直连和三个代理目标。直连正常且代理目标均明确失败才尝试切换；单站异常、证据不全或没有合格备选时保留原选择。告警仍需连续两次异常。
- 备选只读 Mihomo 已有的测速记录，不额外调用节点测速。优先选近期稳定、延迟低的成员，排除过期记录和冷却中的节点。每轮最多尝试两个，切换后通过当前出口验证。均失败时，在选择未被他人改动且原节点仍在的前提下尝试恢复。失败节点冷却 10 分钟。
- 企微监控未运行时，由随 Mihomo 启动的 `usage run` 接替。两者都停止时 Mihomo 仍可转发，但不能自动排障换线。切换影响新连接，不保证已有连接迁移到新节点。

## 企业微信告警和群聊控制

企业微信服务是一个独立的常驻进程，由 procd 启动并开机自启。它每 15 秒检查一次本机状态。异常要连续确认两次才告警，恢复时附上中断时长。

它推送这些通知：

- 分流掉线、分流出口故障和内网不通。判定出口故障之前，它先确认 WAN 直连可用。
- 路由器内存占用连续两次达到 95% 时告警，降到 90% 以下时发恢复提醒。
- 策略组换了出口节点，包括网页或第三方面板做的切换。
- 订阅到期前 3 天和到期时提醒。流量用到 90% 和用完时也提醒。
- 内网 VPN 连接成功、掉线和恢复。只有装了内网 VPN 客户端时才推送。

有两种接入方式，可以同时使用：

| 方式 | 能做什么 | 需要什么 |
|---|---|---|
| 群 Webhook | 推送文字告警 | 群机器人的 Webhook 地址，`curl` 和 `ca-bundle` |
| 智能机器人长连接 | 推送带按钮的告警卡，在群里 @ 机器人或私聊机器人做查询和操作 | Bot ID、Secret 和成员 User ID，`openssl-util` 和 `ca-bundle` |

机器人配置是一个 JSON 对象。`group` 和 `webhook` 可以不写。

```json
{
  "bot_id": "<Bot ID>",
  "secret": "<长连接 Secret>",
  "user_id": "<管理员的 User ID>",
  "group": {
    "chat_id": "<群的 chatid>",
    "bot_name": "<群里显示的机器人名字>",
    "member_ids": ["<授权成员的 User ID>"]
  },
  "webhook": "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=<密钥>"
}
```

常用的命令如下。

```sh
wrt-proxy wecom configure < bot.json      # 从标准输入导入机器人 JSON；不给输入时提示隐藏输入 Webhook
wrt-proxy wecom enable                    # 启动服务并设置开机自启；改配置后再运行一次以加载
wrt-proxy wecom test                      # 经 Webhook 发一条测试消息
wrt-proxy wecom test card                 # 经机器人发一张测试告警卡
wrt-proxy wecom bind start '<机器人名字>'  # 绑定群：按提示在群里发验证码
wrt-proxy wecom alerts cards              # 告警改为卡片；还有 text、cards-with-webhook 和 cards-both
wrt-proxy wecom doctor                    # 自检服务、长连接、群授权和最近的投递结果
wrt-proxy wecom disable                   # 停止服务并取消开机自启
```

配置保存在 `/etc/wrt-proxy-wecom.json`，权限是 0600。

### 回查分流出口异常

企微监控运行时，当前代理首次探测失败即记录现场，连续两次失败且直连可用才告警。首次失败（`first`）、确认（`confirmed`）、恢复（`recovered`）按同一故障编号关联。单次失败后正常记为 `transient`；无法用直连确认时记为 `unattributed`，不代表代理已断网。策略组切换通知不触发这项采集。

策略组换线后，首次探测失败且直连可用时开始计时。至少 30 秒后复测同一节点仍失败且直连正常才通知。期间恢复不推送；确认前换线会留下「换线前未确认」记录，不算已恢复或持续中断，新节点重新计时。

多个组共用同一故障节点时合并通知。即使还有组在等复测，也要等最后一个受影响的组确认连通才发恢复通知。原节点已测通后再失败，按新故障告警。企微服务重启后，在历史保留期内沿用原告警的事件编号、起点和分组。历史仍按组记录，合并告警卡的复测和处理针对事件编号对应的分组。手动切换通知和默认出口告警保持独立。

```sh
wrt-proxy wecom capture                       # 本次开机的记录，逐行 JSON
wrt-proxy wecom capture since 1798124400      # 从指定 Unix 秒开始
wrt-proxy wecom capture fault-3-1798124400    # 换成首条记录中的 id
wrt-proxy wecom capture check                 # 当场采集和对照，不写历史、不发告警
```

`proxy` 和 `direct` 是原始探测，`snapshot` 是节点与资源快照；备选只读取缓存，不触发节点测速。另行补测（`followup`）最短间隔 90 秒，经代理访问 Google、Cloudflare、GitHub 并直连百度。`phase` 表示可观察到的阶段，`curl_exit=28` 表示超时；代理背后的远程 DNS 和链路故障不能仅凭本机探测判定。补测晚于原始探测，成功不代表之前没有故障。

节点仅保留匿名标识，不记录访问内容。记录位于 `/var/run/wrt-proxy-exit.jsonl`，权限 0600，最多 256 KiB，超限丢弃最旧记录；OpenWrt 重启后清空。没有记录时查询不输出内容。

### 动作权限

机器人的每个动作有一个权限值：

- `off`：文字命令和卡片按钮都停用，帮助和菜单里也不显示。
- `admin`：只有配置里的 `user_id` 能用。
- `members`：群里的授权成员（`member_ids`）也能用。

```sh
wrt-proxy wecom actions                        # 列出动作 ID、说明、当前值和默认值
wrt-proxy wecom actions set vpn.connect admin  # 只让管理员连接内网 VPN
```

没设置的动作用默认值。服务在运行时，`actions set` 会重新加载服务。

在群里 @ 机器人发送「菜单」会打开卡片菜单。切换订阅和节点这类写操作，要由发起人在 60 秒内确认。卡片交互见 [wecom-card-spec.md](wecom-card-spec.md)。

### 设备名

告警前缀和卡片标题里的设备名默认是“路由器”。有多台路由器时，给每台起一个名字：

```sh
wrt-proxy wecom name 书房   # 最多 16 个字符，不能有空格；不带名字时显示当前的设备名
```

## 内网 VPN（可选）

内网 VPN 功能只驱动一个客户端 `l2tp-ipsec-client`。这个客户端要提供 `/etc/init.d/l2tp-ipsec-client` 和 ubus 对象 `l2tp-ipsec-client`。它不在本仓库里。路由器上没有这个客户端时，面板、命令行帮助和企业微信都不显示内网 VPN 的操作。

- `wrt-proxy vpn connect` 和 `wrt-proxy vpn disconnect` 手动连接和断开。在面板的概览页按 `V` 也可以管理。
- `wrt-proxy vpn socks enable` 在 7895 端口开一个带密码的 SOCKS5 入口。入口只放行 Mihomo 基础配置里走 `DIRECT` 的域名规则。外面的 Clash 类客户端可以经这个入口和路由器上的内网 VPN 访问这些域名。你需要在防火墙里放行 wan 到本机的 TCP 7895。
- `wrt-proxy vpn socks show` 输出可以粘贴进客户端的配置片段。片段里有密码。
- `wrt-proxy vpn socks configure` 从标准输入读取片段的设置。密码不变。

  ```sh
  echo '{"username":"vpn","proxy_name":"router-vpn","group_name":"内网 VPN","vpn_node":"<客户端里能直连内网的节点>","health_url":"https://intranet.example.test/health"}' \
    | wrt-proxy vpn socks configure
  ```

  `vpn_node` 和 `health_url` 都配置时，片段里有一个 fallback 分组：在内网里走直连节点，离开内网后走这个入口。设置和密码保存在 `/etc/wrt-proxy-vpn-socks`，权限是 0600。

## 按设备统计流量

`mihomo-lite` 服务除了 Mihomo，还运行一个采样器 `wrt-proxy usage run`，它随 Mihomo 启停。采样器每 5 秒读一次 Mihomo 的连接，按设备、按天记录经订阅节点的流量。账本保留 8 天，保存在 `/etc/wrt-proxy-usage.json`。

`wrt-proxy usage show --days 7` 输出 JSON。面板的订阅详情页（订阅页按 `I`）显示排行。

账本只统计经过 Mihomo 的流量。目标是国内 IPv4 地址的连接在 nftables 里直接放行，不经过 Mihomo。这部分直连流量既不记到设备，也不算进「未采到（含直连）」。

「未采到（含直连）」等于 Mihomo 总流量的增量减去采样看到的连接的增量。下面两种流量会记到这里：

- 两次采样之间开始又结束的连接。
- 连接在最后一次采样之后、关闭之前的流量。一条连接最多少记约 5 秒的流量。在路由器上以 1.2 MB/s 下载 100 MiB 时，设备少记了约 5%。

经过 Mihomo 但按规则直连的连接，采样看到时不记到任何设备，没看到时记到这里。名称里的“含直连”指的是这部分。

## 内存预算

- Mihomo 由 `/etc/init.d/mihomo-lite` 启动，环境变量是 `GOMEMLIMIT=32MiB GOGC=50 GOMAXPROCS=2`。
- `wrt-proxy` 的工作线程大多用 256 KiB 的栈。面板的后端线程用 512 KiB。
- 面板空闲时不查询，也不定时刷新。
- 本项目在真机上用这些门槛验收面板：
  - 首屏延迟的 P95 不超过 500 ms，方向键响应的 P95 不超过 100 ms。
  - 空闲 60 秒内，CPU 平均不超过单核的 0.5%，查询 0 次。
  - 常驻内存不超过 8 MiB。刷新时连同查询子进程不超过 16 MiB。
- `scripts/bench_panel.py` 在电脑上对比两个版本的面板。`scripts/bench_router.py` 在路由器上对比两个 ARMv7 版本。路由器可用内存低于 18 MiB 时，`bench_router.py` 放弃这一轮。

## 和同类项目的区别

下表的描述来自各项目自己的 README，2026-12-09 核对。

| 项目 | 自述 | 界面 | 运行位置 |
|---|---|---|---|
| [OpenClash](https://github.com/vernesong/OpenClash) | 面向 OpenWrt 的 LuCI 插件，管理 Mihomo 内核，做分流和透明代理 | LuCI 网页 | OpenWrt 软件包 |
| [Nikki](https://github.com/nikkinikki-org/OpenWrt-nikki) | Transparent Proxy with Mihomo on OpenWrt | LuCI 网页 | OpenWrt 软件包，要求 OpenWrt 24.10 以上和 firewall4 |
| [ShellCrash](https://github.com/juewuy/ShellCrash) | 在 Shell 环境下部署和管理 mihomo 和 sing-box 内核的脚本工具 | Shell 菜单 | OpenWrt 和多种 Linux 设备 |
| [clashtui](https://github.com/JohanChane/clashtui) | 支持 Mihomo 和 sing-box 的终端界面代理管理工具 | 终端界面和命令行 | Linux、macOS 和 Windows |
| [mihomo-rs](https://github.com/DINGDANGMAOUP/mihomo-rs) | 管理和控制 mihomo 代理服务的 Rust SDK 和命令行工具 | 库和命令行 | 本机 |
| [clashctl](https://github.com/George-Miao/clashctl) | 通过 Clash RESTful API 交互的终端界面和命令行 | 终端界面和命令行 | 能访问 Clash API 的电脑 |

`wrt-proxy` 和它们的不同之处如下：

- 和 OpenClash、Nikki 一样，`wrt-proxy` 运行在路由器上，并负责防火墙和 DNS。它不用 LuCI，用 SSH 终端面板和命令行。
- 和 ShellCrash 一样，`wrt-proxy` 在 SSH 里操作。它是一个编译好的程序，只支持 OpenWrt ARMv7 和 Mihomo。
- clashtui、mihomo-rs 和 clashctl 的 README 面向电脑上的 Mihomo 或 Clash，没有提到路由器上的防火墙和 DNS。`wrt-proxy` 只做路由器这一种场景。
- `wrt-proxy` 把发布包控制在 1 MiB 以内，并带企业微信告警和按设备的流量统计。

## 开发检查

在仓库根目录运行下面的命令。CI（`.github/workflows/ci.yml`）在 Linux 上运行同样的命令。

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -- --test-threads=2
python3 -B -m unittest discover -s scripts/tests
```

- `tests/cli.rs` 在真实的伪终端里测试面板，覆盖 80×24 和 36×10 两种尺寸。只跑模拟场景的面板测试：`cargo test --locked --test cli offline_mock`。
- `scripts/tests` 在一个模拟的路由器根目录里测试安装器和打包脚本，不需要路由器。
- 提交说明的格式见 [AGENTS.md](AGENTS.md) 的「提交」一节。CI 用 `scripts/check_commits.py` 检查每个新提交。
- 改了依赖、编译配置或发布体积后，运行 `sh scripts/build-release.sh`，确认发布包仍在 1 MiB 以内。
- 给 AI 编程助手的约定见 [AGENTS.md](AGENTS.md)。

## 代码结构

| 位置 | 内容 |
|---|---|
| `src/main.rs` | 入口，区分交互面板和命令行 |
| `src/app.rs`、`src/app/` | 面板的页面状态和操作确认 |
| `src/view.rs`、`src/view/` | 页面布局和绘制，使用 ratatui |
| `src/terminal.rs` | 按键、后端结果和终端恢复 |
| `src/backend.rs` | 面板调用同一个可执行文件的 `tui-api v1` 和命令行 |
| `src/commands.rs` | 「更多」页的命令目录 |
| `src/core/` | 路由器侧的逻辑，调用 Mihomo、ubus、nft 等系统工具 |
| `src/core/cli.rs`、`src/core/cli/help.txt` | 命令行解析和帮助文本 |
| `src/core/usage/` | 设备流量采样器和按天的账本 |
| `src/core/wecom/` | 企业微信告警、卡片和群聊控制 |
| `tests/` | 集成测试 |
| `tests/fixtures/mock-router` | 模拟路由器后端 |
| `scripts/` | 构建、打包、安装和性能对比脚本 |

## 许可

[MIT](LICENSE)
