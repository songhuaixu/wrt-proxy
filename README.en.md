# wrt-proxy

[中文](README.md) | English

`wrt-proxy` is a terminal tool that manages Mihomo on OpenWrt. It is one Rust executable, built for routers with little memory. Run it with no arguments in an SSH terminal and it opens an interactive panel. Run it with arguments and it is a command-line tool that scripts can call.

This project is published to show the code. It comes with no promise of support. The program's interface is in Chinese only: the panel, the command output, the help text and the WeCom messages. This README is the only English text.

## What it does

`wrt-proxy` manages Mihomo on the router and owns the firewall and DNS settings that a transparent proxy needs:

- **Routing.** nftables TProxy sends the LAN's IPv4 TCP and UDP traffic to Mihomo. LAN addresses and mainland China IPv4 addresses go direct. Other public traffic goes through subscription nodes. The dnsmasq upstream points to Mihomo's DNS. 1,500 popular Chinese sites and top-level domains such as `.cn` resolve directly through the encrypted DNS of AliDNS and DNSPod, so they usually get mainland addresses and go direct. `nameserver-policy` in the config takes priority: domains it names, and their subdomains, are left out, and the whole list is left out when it uses `geosite:` or `rule-set:`. While routing is on, IPv6 forwarding from LAN to WAN is blocked.
- **Subscriptions.** Manage several subscriptions. See traffic, expiry dates and how much subscription traffic each device used.
- **Nodes.** Switch nodes and policy groups, test latency, and score nodes by their exit IP.
- **Diagnostics.** Run network diagnostics. Look up which routing rule a domain or IP matched.
- **Operations.** WeCom (WeChat Work) alerts and group chat control, optional intranet VPN management, and memory monitoring.

## Highlights

- **Transparent proxy for the whole LAN.** Devices on the LAN need no settings.
- **A size and memory budget.** The release package is at most 1 MiB and the binary at most 2 MiB. Packaging fails above either limit. The program uses no async runtime such as tokio, and its worker threads have fixed stack sizes. No TLS library is compiled in. HTTPS goes to the TLS code already on the router: `openssl s_client` by default, or an embedded helper that links the system Mbed TLS at run time.
- **An SSH panel that works on a phone in portrait.** When the terminal shrinks to 36 columns × 10 rows, the panel switches to a compact layout.
- **Operations through WeCom.** Alert cards have buttons. In a group chat you can query status, switch subscriptions and nodes, and test and score nodes.
- **Rule-hit lookup.** Enter a domain or IP. The panel reads Mihomo's open connections and shows the matched rule, the policy groups on the path and the exit.
- **Per-device usage.** A sampler records, per device and per day, the bytes that went through subscription nodes.
- **Subscription transactions.** Every subscription write starts with a backup. When the write fails, the program restores the old subscription files, restarts Mihomo with the old configuration and restores the manually selected node.

## Requirements

- OpenWrt on an ARMv7 CPU. The release build targets `armv7-unknown-linux-musleabihf`.
- procd, dnsmasq, ubus, uci, `nft`, and an `ip` command that supports `ip rule`.
- A kernel with nftables `tproxy`. On OpenWrt the package is `kmod-nft-tproxy`.
- `curl` and `ca-bundle`, to download Mihomo, the China IPv4 list and subscriptions.
- `openssl-util`, for the WeCom bot and node scoring.
- About 55 MiB free on the overlay. The Mihomo binary that `wrt-proxy setup` installs is 56,098,942 bytes unpacked. During the download, `/tmp` also holds the archive of about 20 MiB.

## Build

Builds run on macOS. `scripts/setup-build.sh` supports Apple Silicon and Intel Macs only.

1. Install Rust with rustup. Have `python3` and `curl`.
2. Prepare the cross-compiling tools. You can run the script again at any time.

   ```sh
   sh scripts/setup-build.sh
   ```

   The script installs the Rust target `armv7-unknown-linux-musleabihf`, Zig 0.17.1 and zopfli 0.8.3. The tools go to `target/wrt-proxy-toolchain`. Set `WRT_PROXY_BUILD_TOOLS_DIR` to put them elsewhere. Zig compiles only the Mbed TLS helper (`build.rs`). The main program links with Rust's bundled musl and `rust-lld` (`.cargo/config.toml`).

3. Package the release.

   ```sh
   sh scripts/build-release.sh
   ```

   The output is `target/wrt-proxy-release.tar.gz`. It holds only `wrt-proxy` and `SHA256SUMS`. The script checks that the binary is a static 32-bit ARM ELF of at most 2 MiB. When the plain gzip package is over 1 MiB, the script compresses it again with zopfli. If it is still over 1 MiB, packaging fails.

## Install and upgrade

`scripts/install-release.sh` runs on the router. It checks the package's SHA-256, runs the new release's `--self-check`, then switches the `/usr/sbin/wrt-proxy` link atomically. Releases live in `/usr/libexec/wrt-proxy/releases/`. The router keeps only the current release and one fallback.

First copy the package to a directory on the router. Then feed the installer to the router's `sh` on standard input. Replace `root@192.0.2.1` with your router:

```sh
router=root@192.0.2.1
dir=/tmp/wrt-proxy-upload
sha=$(shasum -a 256 target/wrt-proxy-release.tar.gz | cut -d ' ' -f 1)
ssh "$router" "mkdir -p $dir && cat > $dir/wrt-proxy-release.tar.gz" < target/wrt-proxy-release.tar.gz
ssh "$router" sh -s -- install "$dir" "$sha" < scripts/install-release.sh
```

The installer takes three arguments: the operation, the upload directory and the package's SHA-256. The package in the upload directory must be named `wrt-proxy-release.tar.gz`. Upgrades use the same commands.

To go back to the previous release:

```sh
ssh "$router" sh -s -- rollback - - < scripts/install-release.sh
```

`rollback` ignores the last two arguments, but there must be three. After a rollback the installer restarts the WeCom service if it is running.

With `diagnose` in place of `install`, the installer unpacks the new release and runs its `wrt-proxy diagnose` without installing it.

If the SSH session drops while services switch, the switch still completes. All of the installer's steps are in a `main` function, so the shell reads the whole script before anything runs. During a switch the installer ignores HUP, INT, TERM and PIPE and writes its output to `/tmp/wrt-proxy-switch.log`.

## First setup

In an SSH terminal on the router, run:

```sh
wrt-proxy setup             # install Mihomo, the China IPv4 rules and service scripts; the first run asks for a subscription URL
wrt-proxy check             # check that LAN and WAN each have an IPv4 address on subnets that do not overlap
wrt-proxy start             # start Mihomo, check connectivity, then turn on routing and the proxy DNS
wrt-proxy autostart enable  # optional: turn routing on at boot
wrt-proxy                   # open the panel
```

You can run `setup` again. It keeps the existing subscriptions, configuration and service settings. The subscription URL is not echoed while you type it. A generated configuration must pass `mihomo -t` before it is written.

`setup` downloads two files and checks each against a SHA-256 fixed in the code:

- `mihomo-linux-armv7-v1.19.34.gz`, from the [official Mihomo v1.19.34 release](https://github.com/MetaCubeX/mihomo/releases/tag/v1.19.34).
- `china.txt`, from a [snapshot of the china-operator-ip list](https://github.com/gaoyifan/china-operator-ip/blob/6814ee872bf9a2ef2a84ce4065595e5a60d65dcf/china.txt).

If the router cannot download them, put both files in one directory on the router and run `wrt-proxy setup --offline <directory>`.

`wrt-proxy setup --check` only checks the setup state. `wrt-proxy stop` stops routing and restores the DNS upstream from before routing was turned on. When routing is turned on, the original DNS upstream is also saved to `/etc/wrt-proxy-dns.before`, so it can be restored after a reboot. `wrt-proxy autostart disable` creates `/etc/wrt-proxy-autostart-off` and leaves `/etc/init.d/wrt-proxy` enabled. At boot, the script sees the file, runs only `wrt-proxy stop` to restore DNS, and leaves routing off. The LAN then goes online directly. `wrt-proxy autostart enable` deletes the file.

### Defaults for mainland China

The default configuration targets networks in mainland China:

- Mihomo's `default-nameserver` and `proxy-server-nameserver` are `223.5.5.5` and `119.29.29.29`. Its `nameserver` is `https://1.1.1.1/dns-query`, reached through the `PROXY` group. See `src/core/setup.json`.
- Diagnostics query `223.5.5.5` as the direct upstream DNS (`src/core/diagnostic.rs`).
- The direct connectivity check fetches Baidu at `https://www.baidu.com/`. Diagnostics, the WeCom health check and the policy groups' WAN check all use it (`src/core/diagnostic.rs`, `src/core/wecom/health.rs`, `src/core/nodes/group_health.rs`).
- The proxy connectivity check and the `PROXY` group's health check fetch `https://www.gstatic.com/generate_204`.

To use the tool in another region, change these files and build again.

## Terminal panel

Run `wrt-proxy` in an SSH terminal on a computer or a phone.

| Key | Action |
|---|---|
| `1` to `5`, or `Tab` | Switch between overview, nodes, subscriptions, diagnostics and more |
| Arrow keys, `Enter`, `Esc` | Select, confirm, go back |
| `R` | Refresh the page |
| `Q` | Quit |
| `?` | Show this page's keys |

The panel reads data only when you open a page, press `R` or finish a write. When idle it waits for keys and sends no queries. Writes, and showing a full subscription URL, ask for confirmation first. Subscription URLs are shown masked.

You can open the panel on a computer without a router. A mock backend supplies the data:

```sh
WRT_PROXY_MOCK_SCENARIO=normal cargo run --locked -- --backend "$PWD/tests/fixtures/mock-router"
```

The scenarios are `normal`, `low-memory`, `vpn-offline`, `proxy-offline`, `dns-offline` and `wan-offline`.

## Command line

`wrt-proxy --help` lists every subcommand. These are the common ones.

| Command | Action |
|---|---|
| `wrt-proxy status` | Show the state of routing, Mihomo, available memory and the intranet VPN |
| `wrt-proxy diagnose` | Show routes and DNS settings, then probe the network, DNS and HTTPS |
| `wrt-proxy subscription list` | List subscriptions, update times, traffic, expiry and the current node |
| `wrt-proxy subscription add <name>` | Add a backup subscription; the URL is read from hidden input |
| `wrt-proxy subscription use <name>` | Switch to a saved subscription |
| `wrt-proxy nodes` | List the current subscription's nodes and latency |
| `wrt-proxy nodes select '<node>'` | Pin the `PROXY` group to one node |
| `wrt-proxy nodes score` | Look up each node's exit IP and score it |
| `wrt-proxy usage show --days 7` | Print the last 7 days of subscription traffic per device as JSON |
| `wrt-proxy memory` | Show Mihomo's resident memory and the router's available memory |
| `wrt-proxy monitor start` | Sample memory every 5 minutes into a log |

### Rust-managed default exit (optional)

Upgrading alone does not enable failover. Run `wrt-proxy nodes routing status` to check the setting, live mode and last failover result. For the default `PROXY` URL-test group backed by `primary`, use `wrt-proxy nodes routing enable` while routing is running. `wrt-proxy nodes routing disable` restores Mihomo's original selection policy. **Both operations reload Mihomo and may interrupt connections. Disable this feature before downgrading to a version without it.**

`nodes select '<node>'` pins the exit and suspends automatic changes. `nodes auto` hands it back. Rust keeps a working exit even if a faster node is available. On a failed 90-second probe it checks direct connectivity and three proxied targets. It changes the exit only if the direct check succeeds and all three proxy checks clearly fail. This does not change the two-sample alert threshold.

Candidates come from recent Mihomo health records, not extra node tests. Rust tries at most two alternatives per round, verifies the exit after each change and attempts to restore the original node if both fail and the selection is still under its control. Failed nodes have a ten-minute cooldown. When WeCom is off, `usage run` handles failover. If neither process is running, Mihomo can still forward traffic but automatic failover stops. New connections use the new exit; existing ones may not move.

## WeCom alerts and group chat control

The WeCom service is a separate long-running process. procd starts it and starts it again at boot. It checks the router every 15 seconds. A problem must be seen twice in a row before it alerts, and the recovery message includes how long the outage lasted.

It sends these notifications:

- Routing down, routing exit failure, and intranet unreachable. Before it reports an exit failure, it checks that the direct WAN path works.
- Router memory use at 95% or more in two checks in a row. A recovery message follows when use drops below 90%.
- A policy group changed its exit node, including changes made from a web dashboard or another panel.
- A subscription expires in 3 days or has expired. Traffic use reached 90% or ran out.
- The intranet VPN connected, dropped or recovered. These come only when the intranet VPN client is installed.

There are two ways to connect. You can use both at once.

| Method | What it does | What it needs |
|---|---|---|
| Group webhook | Sends text alerts | The group bot's webhook URL, `curl` and `ca-bundle` |
| Smart bot long connection | Sends alert cards with buttons; answers queries and actions when @-mentioned in a group or in a private chat | Bot ID, secret and member user ID, `openssl-util` and `ca-bundle` |

The bot configuration is one JSON object. `group` and `webhook` are optional.

```json
{
  "bot_id": "<Bot ID>",
  "secret": "<long-connection secret>",
  "user_id": "<admin user ID>",
  "group": {
    "chat_id": "<group chatid>",
    "bot_name": "<bot name shown in the group>",
    "member_ids": ["<authorized member user ID>"]
  },
  "webhook": "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=<key>"
}
```

These are the common commands.

```sh
wrt-proxy wecom configure < bot.json      # import the bot JSON from standard input; with no input it asks for a webhook URL, hidden
wrt-proxy wecom enable                    # start the service and enable it at boot; run again after a config change to reload
wrt-proxy wecom test                      # send a test message through the webhook
wrt-proxy wecom test card                 # send a test alert card through the bot
wrt-proxy wecom bind start '<bot name>'   # bind a group: send the code it prints in the group
wrt-proxy wecom alerts cards              # send alerts as cards; also text, cards-with-webhook and cards-both
wrt-proxy wecom doctor                    # check the service, the connection, group authorization and recent deliveries
wrt-proxy wecom disable                   # stop the service and disable it at boot
```

The configuration is stored in `/etc/wrt-proxy-wecom.json` with mode 0600.

### Action permissions

Each bot action has one permission value:

- `off`: both the text command and the card button are disabled, and the action is hidden from help and menus.
- `admin`: only the `user_id` in the configuration can use it.
- `members`: authorized group members (`member_ids`) can use it too.

```sh
wrt-proxy wecom actions                        # list action IDs, descriptions, current values and defaults
wrt-proxy wecom actions set vpn.connect admin  # let only the admin connect the intranet VPN
```

An action with no value set uses its default. If the service is running, `actions set` reloads it.

In a group, @-mention the bot with 「菜单」 ("menu") to open the card menu. Writes such as switching subscriptions or nodes need confirmation from the person who started them within 60 seconds. The card flows are in [wecom-card-spec.md](wecom-card-spec.md), in Chinese.

### Device name

The alert prefix and card title use the device name 路由器 ("router") by default. With several routers, give each one a name:

```sh
wrt-proxy wecom name study   # at most 16 characters, no spaces; with no name it prints the current one
```

## Intranet VPN (optional)

The intranet VPN feature drives one client only: `l2tp-ipsec-client`. The client must provide `/etc/init.d/l2tp-ipsec-client` and the ubus object `l2tp-ipsec-client`. It is not part of this repository. When the router does not have it, the panel, the help text and WeCom hide every intranet VPN action.

- `wrt-proxy vpn connect` and `wrt-proxy vpn disconnect` connect and disconnect by hand. In the panel, press `V` on the overview page.
- `wrt-proxy vpn socks enable` opens a SOCKS5 entry with a password on port 7895. The entry allows only the domain rules that go `DIRECT` in Mihomo's base configuration. A Clash-style client outside the router can then reach those domains through the entry and the router's intranet VPN. You must allow TCP 7895 from wan to the router in the firewall.
- `wrt-proxy vpn socks show` prints a configuration snippet to paste into the client. The snippet contains the password.
- `wrt-proxy vpn socks configure` reads the snippet settings from standard input. The password stays the same.

  ```sh
  echo '{"username":"vpn","proxy_name":"router-vpn","group_name":"内网 VPN","vpn_node":"<a client node that reaches the intranet directly>","health_url":"https://intranet.example.test/health"}' \
    | wrt-proxy vpn socks configure
  ```

  When both `vpn_node` and `health_url` are set, the snippet has a fallback group: inside the intranet it uses the direct node, outside it uses this entry. The settings and password are stored in `/etc/wrt-proxy-vpn-socks` with mode 0600.

## Per-device usage

Besides Mihomo, the `mihomo-lite` service runs a sampler, `wrt-proxy usage run`, which starts and stops with Mihomo. Every 5 seconds the sampler reads Mihomo's connections and records the traffic that went through subscription nodes, per device and per day. The ledger keeps 8 days in `/etc/wrt-proxy-usage.json`.

`wrt-proxy usage show --days 7` prints JSON. The panel's subscription details page (press `I` on the subscriptions page) shows the ranking.

The ledger counts only traffic that goes through Mihomo. nftables passes connections to mainland China IPv4 addresses directly, so they never reach Mihomo. That direct traffic is not counted for any device, and it is not counted as 未采到（含直连） ("not sampled, including direct") either.

未采到（含直连） is the growth of Mihomo's total traffic minus the growth of the connections that the sampler saw. Two kinds of traffic end up there:

- A connection that opens and closes between two samples.
- The traffic of a connection after its last sample and before it closes. A connection can lose up to about 5 seconds of traffic. On the router, a 100 MiB download at 1.2 MB/s was undercounted by about 5%.

A connection that goes through Mihomo but leaves directly by rule is not counted for any device when the sampler sees it. When the sampler misses it, it is counted here. "Including direct" in the name refers to that traffic.

## Memory budget

- `/etc/init.d/mihomo-lite` starts Mihomo with `GOMEMLIMIT=32MiB GOGC=50 GOMAXPROCS=2`.
- Most `wrt-proxy` worker threads have 256 KiB stacks. The panel's backend thread has 512 KiB.
- An idle panel sends no queries and does not refresh on a timer.
- The project accepts the panel on a real router against these limits:
  - P95 time to first screen of at most 500 ms, and P95 arrow-key response of at most 100 ms.
  - Over 60 idle seconds, average CPU of at most 0.5% of one core, and zero queries.
  - Resident memory of at most 8 MiB, and at most 16 MiB with query subprocesses during a refresh.
- `scripts/bench_panel.py` compares two panel builds on a computer. `scripts/bench_router.py` compares two ARMv7 builds on a router. `bench_router.py` abandons a run when the router has less than 18 MiB available.

## How it differs from similar projects

The descriptions below come from each project's own README, checked on 2026-12-09.

| Project | Self-description | Interface | Runs on |
|---|---|---|---|
| [OpenClash](https://github.com/vernesong/OpenClash) | A LuCI plugin for OpenWrt that manages the Mihomo core for rule-based routing and transparent proxy | LuCI web UI | OpenWrt package |
| [Nikki](https://github.com/nikkinikki-org/OpenWrt-nikki) | Transparent Proxy with Mihomo on OpenWrt | LuCI web UI | OpenWrt package; needs OpenWrt 24.10 or later and firewall4 |
| [ShellCrash](https://github.com/juewuy/ShellCrash) | A script tool to deploy and manage mihomo and sing-box cores in shell environments | Shell menu | OpenWrt and many Linux devices |
| [clashtui](https://github.com/JohanChane/clashtui) | A terminal UI proxy management tool for Mihomo and sing-box | Terminal UI and CLI | Linux, macOS and Windows |
| [mihomo-rs](https://github.com/DINGDANGMAOUP/mihomo-rs) | A Rust SDK and command-line tool for managing and controlling the mihomo proxy service | Library and CLI | Local machine |
| [clashctl](https://github.com/George-Miao/clashctl) | A TUI and CLI to interact with the Clash RESTful API | Terminal UI and CLI | A computer that can reach the Clash API |

Here is how `wrt-proxy` differs:

- Like OpenClash and Nikki, `wrt-proxy` runs on the router and owns the firewall and DNS settings. It has no LuCI UI. It uses an SSH terminal panel and a command line.
- Like ShellCrash, `wrt-proxy` is used over SSH. It is one compiled program and supports only OpenWrt on ARMv7 with Mihomo.
- The READMEs of clashtui, mihomo-rs and clashctl target Mihomo or Clash on a computer and do not mention firewall or DNS setup on a router. `wrt-proxy` covers only the router case.
- `wrt-proxy` keeps its release package within 1 MiB, and includes WeCom alerts and per-device usage.

## Development checks

Run these commands from the repository root. CI (`.github/workflows/ci.yml`) runs the same commands on Linux.

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -- --test-threads=2
python3 -B -m unittest discover -s scripts/tests
```

- `tests/cli.rs` tests the panel in a real pseudo-terminal at 80×24 and 36×10. To run only the mock-scenario panel tests: `cargo test --locked --test cli offline_mock`.
- `scripts/tests` tests the installer and the packaging script in a mock router root. No router is needed.
- Commit messages follow the "提交" section of [AGENTS.md](AGENTS.md). They are written in Chinese. CI checks every new commit with `scripts/check_commits.py`.
- After you change dependencies, build settings or anything that affects size, run `sh scripts/build-release.sh` and check that the package is still within 1 MiB.
- Rules for AI coding assistants are in [AGENTS.md](AGENTS.md), in Chinese.

## Code layout

| Path | Contents |
|---|---|
| `src/main.rs` | Entry point; picks the interactive panel or the command line |
| `src/app.rs`, `src/app/` | Panel page state and confirmations |
| `src/view.rs`, `src/view/` | Page layout and drawing, with ratatui |
| `src/terminal.rs` | Keys, backend results and terminal restore |
| `src/backend.rs` | How the panel calls the same executable through `tui-api v1` and the command line |
| `src/commands.rs` | The command list on the "more" page |
| `src/core/` | Router-side logic that calls Mihomo, ubus, nft and other system tools |
| `src/core/cli.rs`, `src/core/cli/help.txt` | Command-line parsing and help text |
| `src/core/usage/` | The per-device usage sampler and daily ledger |
| `src/core/wecom/` | WeCom alerts, cards and group chat control |
| `tests/` | Integration tests |
| `tests/fixtures/mock-router` | The mock router backend |
| `scripts/` | Build, packaging, install and benchmark scripts |

## License

[MIT](LICENSE)
