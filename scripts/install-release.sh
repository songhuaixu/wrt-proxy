#!/bin/sh
# Installs, upgrades or rolls back wrt-proxy on the router. The updater streams
# this file through `ssh … sh -s`, so all work happens in main, called on the
# last line: the shell has read the whole script before anything runs.
#
# An install made under the old name asus-proxy migrates once: the installer
# stops its services, copies its /etc files, switches the command links and
# starts the same services under the new name. A rollback runs the same switch
# in reverse. A record on flash lets the next run undo or finish a switch that
# a crash or power cut interrupted. Once an upgrade replaces that fallback, the
# installer deletes what the old name left.
set -eu
umask 077

new_cmd=/usr/sbin/wrt-proxy
new_root=/usr/libexec/wrt-proxy
old_cmd=/usr/sbin/asus-proxy
old_root=/usr/libexec/asus-proxy
# The fallback "asus-proxy" of a migrated install: a link to the old activation.
old_slot=$new_root/asus-proxy
# "<forward|back> <proxy> <autostart> <wecom> <monitor>" while a switch runs.
record=$new_root/switch
lock=/tmp/wrt-proxy-update.lock
log=/tmp/wrt-proxy-switch.log
stage=
locked=0
logged=
status=0

fail() { printf '错误：%s\n' "$*" >&2; exit 1; }

hex_release() {
  case "$1" in
    ''|*[!0123456789abcdef]*) return 1;;
    *) [ "${#1}" -eq 64 ];;
  esac
}

present() { [ -e "$1" ] || [ -L "$1" ]; }

executable() { [ -f "$1" ] && [ ! -L "$1" ] && [ -x "$1" ]; }

# A layout root is /usr/libexec/<name>; its releases carry a binary of that name.
release_bin() { printf '%s/releases/%s/%s' "$1" "$2" "${1##*/}"; }

matches_checksum() (
  cd "$1" &&
    [ -f SHA256SUMS ] && [ ! -L SHA256SUMS ] &&
    checksum=$(sha256sum "$2") &&
    printf '%s\n' "$checksum" | cmp -s SHA256SUMS -
)

# Checks that release $2 of layout $1 is intact and runs on this router.
verify_release() {
  executable "$(release_bin "$1" "$2")" &&
    matches_checksum "$1/releases/$2" "${1##*/}" &&
    "$(release_bin "$1" "$2")" --self-check
}

owned_directory() {
  [ ! -L "$1" ] && { [ ! -e "$1" ] || [ -d "$1" ]; } || fail '版本目录无效。'
}

cleanup() {
  [ -z "$stage" ] || rm -rf "$stage"
  [ "$locked" -eq 0 ] || rm -f "$lock"
  # Shows this run's part of the log, if the session is still there.
  [ -z "$logged" ] || tail -c "+$((logged + 1))" "$log" >&3 2>/dev/null || true
}

# From here on a switch must finish even when the SSH session drops: the
# signals a lost session sends are ignored, and output goes to a file. A
# release program writing to a closed pipe would abort halfway.
begin_switch() {
  [ -z "$logged" ] || return 0
  trap '' HUP INT TERM PIPE
  printf '正在切换服务，输出写入 %s，结束后显示。\n' "$log" || true
  logged=0
  if [ -f "$log" ]; then
    logged=$(wc -c < "$log")
    logged=${logged##* }
  fi
  exec 3>&1 >>"$log" 2>&1
  printf '== %s %s\n' "$operation" "$(date)"
}

# The lock is a link to the installer's PID, so the next run recognises a lock
# left by a killed installer: that PID no longer runs.
take_lock() {
  if ! ln -s "$$" "$lock" 2>/dev/null; then
    holder=$(readlink "$lock" 2>/dev/null) || holder=
    case "$holder" in
      ''|*[!0123456789]*) fail "已有命令安装正在进行。如确认没有，删除 $lock 后重试。";;
    esac
    ! kill -0 "$holder" 2>/dev/null || fail '已有命令安装正在进行。'
    rm -f "$lock"
    ln -s "$$" "$lock" 2>/dev/null || fail '已有命令安装正在进行。'
  fi
  locked=1
}

# Reads the release pair the command link $1 selects in layout $2 into active
# and previous. The link points at activations/<active>[.<previous>].
read_pair() {
  [ -L "$1" ] || return 1
  pointer=$(readlink "$1") || return 1
  case "$pointer" in
    "$2/activations/"*) pair=${pointer#"$2/activations/"};;
    *) return 1;;
  esac
  active=${pair%%.*}
  previous=
  case "$pair" in *.*) previous=${pair#*.};; esac
  hex_release "$active" && [ "$previous" != "$active" ] &&
    [ -L "$pointer" ] && [ "$(readlink "$pointer")" = "$(release_bin "$2" "$active")" ]
}

# new: /usr/sbin/wrt-proxy belongs to this installer; its fallback may be the
# migrated asus-proxy install. old: an asus-proxy install made by the last
# installer before the rename. none: nothing yet.
read_layout() {
  if present "$new_cmd"; then
    read_pair "$new_cmd" "$new_root" &&
      { [ -z "$previous" ] || hex_release "$previous" || [ "$previous" = asus-proxy ]; } ||
      fail '现有 wrt-proxy 命令不属于版本安装器。'
    layout=new
  elif present "$old_cmd"; then
    read_pair "$old_cmd" "$old_root" &&
      { [ -z "$previous" ] || hex_release "$previous" || [ "$previous" = legacy ]; } ||
      fail '现有 asus-proxy 不能直接迁移。请先用改名前的安装器升级到最后一个 asus-proxy 版本。'
    layout=old
  else
    layout=none
  fi
}

# Atomically points the link $2 at $1: one rename replaces the old link.
place_link() {
  staging=${2%/*}/.wrt-proxy-link
  rm -rf "$staging" || return 1
  [ "$(readlink "$2" 2>/dev/null)" != "$1" ] || return 0
  mkdir "$staging" && ln -s "$1" "$staging/${2##*/}" &&
    mv -f "$staging/${2##*/}" "${2%/*}/" && rmdir "$staging"
}

# Creates or checks the activation link of release $2 in layout $1 with
# fallback $3 (may be empty), and names it in link.
activation() {
  link=$1/activations/$2${3:+.$3}
  target=$(release_bin "$1" "$2")
  if [ -L "$link" ]; then
    [ "$(readlink "$link")" = "$target" ] || { printf '错误：激活入口 %s 不一致。\n' "$link" >&2; return 1; }
  else
    [ ! -e "$link" ] && ln -s "$target" "$link" ||
      { printf '错误：无法创建激活入口 %s。\n' "$link" >&2; return 1; }
  fi
}

# Makes release $2 of layout $1 its command, with fallback $3 (may be empty).
activate() {
  activation "$@" && place_link "$link" "/usr/sbin/${1##*/}" || fail '无法切换命令链接。'
}

# One line per process running a program from directory $1: PID, the file it
# runs, then its arguments. Matching the file, not the whole line, keeps a
# command that merely names the directory, such as a grep, out of the list.
processes() {
  for process in /proc/[0-9]*; do
    exe=$(readlink "$process/exe" 2>/dev/null) || continue
    case "$exe" in "$1"/*) ;; *) continue;; esac
    args=$(tr '\000' ' ' 2>/dev/null < "$process/cmdline") || args=
    printf '%s %s %s\n' "${process##*/}" "$exe" "$args"
  done
}

# Refuses while a panel or a one-off command runs from layout $1: it would go
# on managing services under the name the switch leaves. The switch stops the
# services that run from there.
refuse_while_used() {
  users=$(processes "$1" | grep -v -e ' wecom run $' -e ' usage run $' -e ' memory-log ' |
    sed 's/ .*//' | tr '\n' ' ')
  [ -z "$users" ] || fail "请先关闭正在运行的 ${1##*/} 面板或命令（进程 ${users% }）后重试。"
}

# Deletes the activation links of layout $1 except those in $2, and the
# releases except those in $3. A release a process still runs stays.
prune() {
  for entry in "$1"/activations/*; do
    [ -L "$entry" ] || continue
    case " $2 " in *" $entry "*) continue;; esac
    rm -f "$entry" || printf '提示：无法删除旧激活入口 %s。\n' "${entry##*/}" >&2
  done
  in_use=$(processes "$1")
  removed=0
  for release_dir in "$1"/releases/*; do
    name=${release_dir##*/}
    if [ -L "$release_dir" ] || [ ! -d "$release_dir" ] ||
      ! { hex_release "$name" || [ "$name" = legacy ]; }; then
      continue
    fi
    case " $3 " in *" $name "*) continue;; esac
    case "$in_use" in
      *"$release_dir/"*) printf '保留仍在运行的旧版本 %s，下次更新时清理。\n' "$name"; continue;;
    esac
    if rm -rf "$release_dir"; then
      removed=$((removed + 1))
    else
      printf '提示：无法删除旧版本 %s。\n' "$name" >&2
    fi
  done
  [ "$removed" -eq 0 ] || printf '已清理 %s 个旧版本。\n' "$removed"
}

# Keeps the live release, its one fallback and the live activation link. The
# overlay has room for very few binaries.
prune_new() {
  read_pair "$new_cmd" "$new_root" || return 0
  prune "$new_root" "$pointer" "$active $previous"
}

unpack_release() {
  for member in wrt-proxy SHA256SUMS; do
    tar -xOzf "$archive" "$member" > "$stage/$member" || fail '发布包缺少必要文件。'
  done
  matches_checksum "$stage" wrt-proxy || fail '发布包内文件的 SHA-256 不一致。'
  size=$(wc -c < "$stage/wrt-proxy")
  [ "${size##* }" -le 2097152 ] || fail 'wrt-proxy 二进制超过 2 MiB。'
  chmod 755 "$stage/wrt-proxy"
  "$stage/wrt-proxy" --self-check || fail 'wrt-proxy 自检失败。'
}

# Unpacks the uploaded release into the new layout, or reuses the identical
# copy already there. Sets n to its version.
store_release() {
  releases=$new_root/releases
  mkdir -p "$releases" "$new_root/activations"
  stage=$(mktemp -d "$releases/.staging.XXXXXXXX")
  unpack_release
  n=$expected
  if present "$releases/$n"; then
    [ -d "$releases/$n" ] && [ ! -L "$releases/$n" ] &&
      cmp -s "$stage/wrt-proxy" "$(release_bin "$new_root" "$n")" &&
      cmp -s "$stage/SHA256SUMS" "$releases/$n/SHA256SUMS" &&
      executable "$(release_bin "$new_root" "$n")" || fail '已存版本与发布包不一致。'
  else
    mv "$stage" "$releases/$n"
    stage=
  fi
}

# Runs a release program, naming it in the log first. The services it starts
# must not inherit fd 3, the session's output.
run() {
  program=$1
  shift
  printf '> %s %s\n' "${program##*/}" "$*"
  "$program" "$@" 3>&-
}

init_enabled() { [ -x "$1" ] && "$1" enabled >/dev/null 2>&1; }

# Reads which services of name $1 are on. Its program $2 reports the monitor.
# wrt-proxy keeps its boot script enabled, so boot can restore DNS, and marks
# autostart off with a file; asus-proxy never wrote that file.
read_states() {
  s_proxy=0 s_autostart=0 s_wecom=0 s_monitor=0
  [ ! -f "/var/run/$1/active" ] || s_proxy=1
  ! init_enabled "/etc/init.d/$1" || [ -e "/etc/$1-autostart-off" ] || s_autostart=1
  ! init_enabled "/etc/init.d/$1-wecom" || s_wecom=1
  monitor=$("$2" monitor status 3>&-) || return 1
  case "$monitor" in *MEMORY_MONITOR=enabled*) s_monitor=1;; esac
}

# Stops every service of name $1 with its program $2, then checks that its
# firewall table and policy rule are gone.
stop_services() {
  run "$2" monitor stop || return 1
  run "$2" wecom disable || return 1
  if [ -e /etc/init.d/mihomo-lite ] || [ -e "/var/run/$1" ]; then
    run "$2" stop || return 1
  fi
  # Only after stop: a power cut before stop restores DNS then boots back into
  # the old proxy instead of leaving DNS pointed at a Mihomo nobody starts.
  if [ -e "/etc/init.d/$1" ]; then
    run "$2" autostart disable || return 1
  fi
  table=${1%-proxy}_proxy
  if nft list table inet "$table" >/dev/null 2>&1; then
    printf '错误：nft 表 %s 仍在。\n' "$table"
    return 1
  fi
  rules=$(ip -4 rule show) || return 1
  if printf '%s\n' "$rules" | grep -q '^10090:'; then
    printf '错误：策略路由规则 10090 仍在。\n'
    return 1
  fi
}

# Starts the recorded services of name $1 with its program $2, autostart
# before start for the reason stop goes first. Lists failed commands in failed.
start_services() {
  failed=
  for step in "$s_autostart autostart enable" "$s_proxy start" "$s_wecom wecom enable" \
    "$s_monitor monitor start"; do
    [ "${step%% *}" = 1 ] || continue
    # shellcheck disable=SC2086 # the words after the flag are the arguments
    run "$2" ${step#* } || failed="$failed
  $1 ${step#* }"
  done
  [ -z "$failed" ]
}

write_record() {
  printf '%s %s %s %s %s\n' "$1" "$s_proxy" "$s_autostart" "$s_wecom" "$s_monitor" > "$record.new" &&
    mv -f "$record.new" "$record" && sync
}

read_record() {
  read -r direction s_proxy s_autostart s_wecom s_monitor extra < "$record" || return 1
  case "$direction" in forward|back) ;; *) return 1;; esac
  for flag in "$s_proxy" "$s_autostart" "$s_wecom" "$s_monitor"; do
    case "$flag" in 0|1) ;; *) return 1;; esac
  done
  [ -z "$extra" ]
}

drop_record() { rm -f "$record" && sync; }

# Starts the recorded services of name $1 with program $2 again after a switch
# that stopped before its commit. When one does not come back the record
# stays, so the next run retries with the states from before the switch.
restore() {
  printf '恢复 %s 的服务。\n' "$1"
  if start_services "$1" "$2"; then
    drop_record
  else
    printf '以下服务未能恢复：%s\n' "$failed"
  fi
}

# Copies each /etc/asus-proxy-* file to /etc/wrt-proxy-*, keeping its mode.
# A copy lands with one rename, so a crash leaves the old target or the copy.
copy_config() {
  staging=/etc/.wrt-proxy-copy
  rm -rf "$staging" && mkdir "$staging" || return 1
  for file in /etc/asus-proxy-*; do
    [ -f "$file" ] && [ ! -L "$file" ] || continue
    name=wrt-proxy-${file#/etc/asus-proxy-}
    cp -p "$file" "$staging/$name" && mv -f "$staging/$name" "/etc/$name" || return 1
  done
  rmdir "$staging" || return 1
  # A setting the old release turned off by deleting its file, after a rollback,
  # stays off: a SOCKS entry closed there must not reopen here. Data files
  # (usage ledger, WeCom history) and settings only the new name has stay.
  for file in /etc/wrt-proxy-tls /etc/wrt-proxy-vpn-socks /etc/wrt-proxy-wecom.json \
    /etc/wrt-proxy-wecom-alert-mode /etc/wrt-proxy-wecom-subscription-notified \
    /etc/wrt-proxy-wecom-muted-*; do
    [ -f "$file" ] && [ ! -L "$file" ] || continue
    present "/etc/asus-proxy-${file#/etc/wrt-proxy-}" || rm -f "$file" || return 1
  done
}

# Swaps name $1 for $2 in /etc/init.d/mihomo-lite when a release of name $1
# wrote it. Each release rewrites only a script that carries its own marker.
# A script without the marker keeps its edits; only the runtime config it
# loads follows the rename, or Mihomo would fall back to its base config.
rename_mihomo() {
  script=/etc/init.d/mihomo-lite
  draft=/etc/init.d/.mihomo-lite.rename
  rm -f "$draft" || return 1
  [ -f "$script" ] || return 0
  marker=
  { IFS= read -r shebang && IFS= read -r marker; } < "$script" || true
  if [ "$marker" = "# $1 mihomo-lite managed" ]; then
    edit="s/$1/$2/g"
  elif grep -qF "/run/$1/config.json" "$script"; then
    edit="s#/run/$1/config\.json#/run/$2/config.json#g"
  else
    return 0
  fi
  sed "$edit" "$script" > "$draft" && chmod 755 "$draft" && mv -f "$draft" "$script"
}

# Reads the old release the fallback slot of a migrated install keeps into a.
read_old_fallback() {
  a=$(readlink "$old_slot") && a=${a#"$old_root/activations/"} && hex_release "$a" &&
    [ "$(readlink "$old_root/activations/$a")" = "$(release_bin "$old_root" "$a")" ]
}

# Migrates an install made under the old name. Nothing changes before the
# record is written. Until the commit, a failure starts the old services again.
migrate() {
  a=$active
  a_bin=$(release_bin "$old_root" "$a")
  verify_release "$old_root" "$a" || fail 'asus-proxy 当前版本校验或自检失败，未迁移。'
  refuse_while_used "$old_root"
  store_release
  # With dependencies and a subscription in place, setup only writes
  # /etc/init.d/wrt-proxy, which autostart needs.
  if [ -e /etc/init.d/asus-proxy ]; then
    "$(release_bin "$new_root" "$n")" setup || fail 'wrt-proxy setup 失败，未迁移。'
  fi
  begin_switch
  # A record kept from a restore that failed holds the states to carry over.
  if ! present "$record"; then
    read_states asus-proxy "$a_bin" || fail '无法读取 asus-proxy 的服务状态，未迁移。'
  fi
  write_record forward || fail '无法写入切换记录，未迁移。'
  # Copy after stop, so the copies hold the last usage ledger and WeCom history.
  if ! stop_services asus-proxy "$a_bin" || ! copy_config; then
    printf '停止 asus-proxy 或复制配置失败，未迁移。\n'
    restore asus-proxy "$a_bin"
    exit 1
  fi
  # The commit point: /usr/sbin/wrt-proxy appears with one rename.
  if ! { activation "$old_root" "$a" "" && place_link "$link" "$old_slot" &&
    activation "$new_root" "$n" asus-proxy && place_link "$link" "$new_cmd"; } &&
    ! present "$new_cmd"; then
    printf '无法切换命令链接，未迁移。\n'
    restore asus-proxy "$a_bin"
    exit 1
  fi
  sync
  complete_forward
}

# The steps after the commit. Each one repeats safely, so a rerun after a
# crash runs them all again. The record stays until both links and the Mihomo
# script carry the new name. A service that fails to start is reported, and
# the switch stays committed.
complete_forward() {
  read_pair "$new_cmd" "$new_root" || fail '无法读取 wrt-proxy 当前版本。'
  n=$active
  read_old_fallback || fail '无法读取改名前的回退版本。'
  renamed=1
  place_link "$new_cmd" "$old_cmd" || { printf '错误：无法把 %s 改为兼容链接。\n' "$old_cmd"; renamed=0; }
  rename_mihomo asus-proxy wrt-proxy || { printf '错误：无法更新 Mihomo 服务脚本。\n'; renamed=0; }
  if ! start_services wrt-proxy "$(release_bin "$new_root" "$n")"; then
    printf '以下服务未能启动，请检查后重试：%s\n' "$failed"
    printf '如需回到改名前的版本，运行更新脚本并加 --rollback。\n'
    status=1
  fi
  prune "$old_root" "$old_root/activations/$a $(readlink "$old_cmd" 2>/dev/null)" "$a"
  prune_new
  [ "$renamed" -eq 0 ] || drop_record
  printf '已迁移到 wrt-proxy 版本 %s。\n' "$n"
}

# Rolls a migrated install back to the asus-proxy release it came from: the
# migration's switch in reverse. The new release and its /etc files stay.
rollback_across() {
  n=$active
  n_bin=$(release_bin "$new_root" "$n")
  read_old_fallback || fail '找不到改名前的 asus-proxy 版本。'
  verify_release "$old_root" "$a" || fail 'asus-proxy 回退版本校验或自检失败，未回退。'
  refuse_while_used "$new_root"
  # Until the commit, /usr/sbin/asus-proxy points at /usr/sbin/wrt-proxy.
  place_link "$new_cmd" "$old_cmd" || fail "无法把 $old_cmd 改为兼容链接，未回退。"
  begin_switch
  if ! present "$record"; then
    read_states wrt-proxy "$n_bin" || fail '无法读取 wrt-proxy 的服务状态，未回退。'
  fi
  write_record back || fail '无法写入切换记录，未回退。'
  if ! stop_services wrt-proxy "$n_bin"; then
    printf '停止 wrt-proxy 失败，未回退。\n'
    restore wrt-proxy "$n_bin"
    exit 1
  fi
  # The commit point: /usr/sbin/asus-proxy selects the old release again.
  if ! place_link "$old_root/activations/$a" "$old_cmd" &&
    [ "$(readlink "$old_cmd")" = "$new_cmd" ]; then
    printf '无法切换命令链接，未回退。\n'
    restore wrt-proxy "$n_bin"
    exit 1
  fi
  sync
  complete_back
}

# The steps after the commit of a rollback; each one repeats safely.
complete_back() {
  read_pair "$old_cmd" "$old_root" || fail '无法读取 asus-proxy 当前版本。'
  a=$active
  renamed=1
  rm -f "$new_cmd" "$new_root"/activations/*.asus-proxy ||
    { printf '错误：无法删除 %s。\n' "$new_cmd"; renamed=0; }
  rename_mihomo wrt-proxy asus-proxy || { printf '错误：无法更新 Mihomo 服务脚本。\n'; renamed=0; }
  if ! start_services asus-proxy "$(release_bin "$old_root" "$a")"; then
    printf '以下服务未能启动，请检查后重试：%s\n' "$failed"
    status=1
  fi
  [ "$renamed" -eq 0 ] || drop_record
  printf '已回退到改名前的 asus-proxy 版本 %s。\n' "$a"
}

# Undoes or finishes a switch that an earlier run left, before this run's
# operation.
finish_switch() {
  present "$record" || return 0
  # Empty: power failed before the record reached flash, so before any change.
  if [ ! -s "$record" ]; then
    rm -f "$record"
    return 0
  fi
  begin_switch
  read_record || fail "无法识别切换记录 $record，请检查后再运行。"
  case "$direction" in
    forward)
      if present "$new_cmd"; then
        printf '上次迁移已提交，补完剩余步骤。\n'
        complete_forward
      else
        printf '上次迁移在提交前中断。\n'
        read_pair "$old_cmd" "$old_root" || fail '找不到 asus-proxy 当前版本，无法恢复服务。'
        restore asus-proxy "$(release_bin "$old_root" "$active")"
      fi;;
    back)
      if [ "$(readlink "$old_cmd" 2>/dev/null)" = "$new_cmd" ]; then
        printf '上次回退在提交前中断。\n'
        read_pair "$new_cmd" "$new_root" || fail '找不到 wrt-proxy 当前版本，无法恢复服务。'
        restore wrt-proxy "$(release_bin "$new_root" "$active")"
      else
        printf '上次回退已提交，补完剩余步骤。\n'
        complete_back
      fi;;
  esac
}

# Deletes what the old name left once no rollback reaches it, that is when the
# live command's fallback is no longer the asus-proxy install. Each step checks
# first, so an interrupted cleanup finishes on the next run.
clean_old_names() {
  read_pair "$new_cmd" "$new_root" && [ "$previous" != asus-proxy ] || return 0
  if [ -d "$old_root" ] && [ -n "$(processes "$old_root")" ]; then
    printf '提示：仍有进程在运行改名前的 asus-proxy，旧名的文件下次安装时清理。\n'
    return 0
  fi
  for script in /etc/init.d/asus-proxy /etc/init.d/asus-proxy-wecom; do
    present "$script" || continue
    if init_enabled "$script"; then
      printf '提示：%s 仍是开机启用状态，已保留。\n' "$script"
    else
      rm -f "$script"
    fi
  done
  for file in /etc/asus-proxy-* /etc/.asus-proxy* /etc/init.d/.asus-proxy*; do
    if [ -f "$file" ] && [ ! -L "$file" ]; then
      rm -f "$file"
    fi
  done
  case "$(readlink "$old_cmd" 2>/dev/null)" in
    "$new_cmd"|"$old_root/"*) rm -f "$old_cmd";;
  esac
  rm -f "$old_slot"
  rm -rf "$old_root"
}

install_release() {
  store_release
  if [ "$layout" = none ]; then
    activate "$new_root" "$n" ""
    printf '已安装 wrt-proxy 版本 %s。首次使用请运行 wrt-proxy setup。\n' "$n"
    return
  fi
  if [ "$active" != "$n" ]; then
    fallback=$active
    if ! verify_release "$new_root" "$active" >/dev/null 2>&1; then
      fallback=
      if hex_release "$previous" && [ "$previous" != "$n" ] &&
        verify_release "$new_root" "$previous" >/dev/null 2>&1; then
        fallback=$previous
      fi
    fi
    activate "$new_root" "$n" "$fallback"
  fi
  printf '已安装 wrt-proxy 版本 %s。\n' "$n"
  prune_new
}

rollback_release() {
  [ -n "$previous" ] || fail '没有可用的回退版本。'
  if [ "$previous" = asus-proxy ]; then
    rollback_across
    return
  fi
  verify_release "$new_root" "$previous" || fail '回退版本校验或自检失败。'
  fallback=$active
  verify_release "$new_root" "$active" >/dev/null 2>&1 || fallback=
  activate "$new_root" "$previous" "$fallback"
  printf '已回退 wrt-proxy 版本至 %s。\n' "$previous"
  # The bot keeps running the release it started with until it restarts.
  wecom=/etc/init.d/wrt-proxy-wecom
  restarted=1
  if [ -x "$wecom" ] && "$wecom" running >/dev/null 2>&1; then
    "$wecom" restart || restarted=0
  fi
  prune_new
  [ "$restarted" -eq 1 ] || fail "版本已回退，企微服务重启失败。请运行 $wecom restart。"
}

main() {
  # No command may read the rest of the script from the SSH stream.
  exec </dev/null
  [ "$#" -eq 3 ] || fail '版本安装参数不完整。'
  operation=$1
  upload_dir=$2
  expected=$3
  case "$operation" in
    install|diagnose)
      hex_release "$expected" || fail '发布包 SHA-256 格式错误。'
      archive=$upload_dir/wrt-proxy-release.tar.gz
      [ -f "$archive" ] || fail '找不到上传的发布包。'
      size=$(wc -c < "$archive")
      [ "${size##* }" -le 1048576 ] || fail '发布包超过 1 MiB。'
      actual=$(sha256sum "$archive")
      [ "${actual%% *}" = "$expected" ] || fail '上传发布包 SHA-256 不一致。'
      ;;
    rollback) ;;
    *) fail '未知的版本安装操作。';;
  esac

  trap cleanup EXIT
  trap 'exit 1' HUP INT TERM PIPE
  if [ "$operation" = diagnose ]; then
    stage=$(mktemp -d "$upload_dir/.diagnose.XXXXXXXX")
    unpack_release
    "$stage/wrt-proxy" diagnose
    return
  fi

  take_lock
  for directory in "$new_root" "$new_root/releases" "$new_root/activations"; do
    owned_directory "$directory"
  done
  # Drafts a killed run may have left; the lock makes them stale.
  rm -rf /usr/sbin/.wrt-proxy-link "$new_root/.wrt-proxy-link" /etc/.wrt-proxy-copy \
    /etc/init.d/.mihomo-lite.rename "$record.new" "$new_root"/releases/.staging.*
  finish_switch
  read_layout
  case "$operation:$layout" in
    install:new|install:none) install_release;;
    install:old) migrate;;
    rollback:new) rollback_release;;
    rollback:old)
      # The fallback slot still names the live release right after a rollback.
      [ "$(readlink "$old_slot" 2>/dev/null)" = "$(readlink "$old_cmd")" ] ||
        fail '当前是改名前的 asus-proxy 安装，没有可回退的 wrt-proxy 版本。'
      printf '已是改名前的 asus-proxy 版本，没有更早的版本可回退。\n';;
    rollback:none) fail '没有已安装的 wrt-proxy。';;
  esac
  clean_old_names
  if present "$record"; then
    printf '切换没有完成，记录保留在 %s，下次运行安装时继续。\n' "$record"
    status=1
  fi
  exit "$status"
}

main "$@"
