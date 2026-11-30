#!/usr/bin/env bash
# ============================================================================
# scripts/restart-daemon.sh 的行为测试
# ============================================================================
# 全部用例跑在「假 HOME + 假 repo + PATH shim」里：
#   - systemd / curl / cargo 都被 shim 顶掉，一条真 systemctl 也不会漏到机器上；
#   - deploy-daemon.sh 换成一个只记录「被哪个子命令调过」的假货 —— 这个脚本的
#     职责就是「决定该走 restart 还是 install」，被测的正是这个决定；
#   - $BIN 与 release 产物都是真 ELF 的副本（/bin/sleep、/bin/true）：脚本要用
#     /proc/<MainPID>/exe 证明「跑的是装进去的那个文件」，脚本文件做不到这点。
#   - 分离路径被 shim 顶掉（systemd-run / setsid 只记录被调过）：真起 transient unit
#     不属于这里的被测范围，而这个脚本默认就是前台同步执行。
#
# 用法: bash scripts/tests/restart-daemon.sh [用例名过滤子串]
# ============================================================================

set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
SCRIPT_SRC="$REPO_ROOT/scripts/restart-daemon.sh"
[[ -f "$SCRIPT_SRC" ]] || { printf 'not found: %s\n' "$SCRIPT_SRC" >&2; exit 2; }

FILTER="${1:-}"
TESTS_OK=0
TESTS_FAILED=0
FAILED_NAMES=()
CURRENT=""
CASE_FAILS=0
SANDBOX=""
FAKE_HOME=""
FAKE_REPO=""
SHIM_DIR=""
UNIT=""

cleanup_sandbox() {
  if [[ -n "$SANDBOX" && -d "$SANDBOX" ]]; then
    local pid exe
    pid="$(cat "$SANDBOX/state/mainpid" 2>/dev/null || true)"
    if [[ -n "$pid" && "$pid" != "0" ]]; then
      exe="$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)"
      exe="${exe% (deleted)}"
      if [[ "$exe" == "$FAKE_HOME/.local/bin/peco-daemon" ]]; then
        kill "$pid" 2>/dev/null
      fi
    fi
    rm -rf "$SANDBOX"
  fi
  SANDBOX=""
}

trap cleanup_sandbox EXIT

# ── 断言 ──────────────────────────────────────────────────────────────────
ok() { CASE_FAILS=$((CASE_FAILS + 1)); printf '    x %s: %s\n' "$CURRENT" "$1"; }
check_eq() { [[ "$1" == "$2" ]] || ok "$3 (expected [$1], got [$2])"; }
check_ne() { [[ "$1" != "$2" ]] || ok "$3 (both [$1])"; }
check_contains() {
  case "$2" in
    *"$1"*) return 0 ;;
  esac
  ok "$3 (missing [$1] in: $2)"
}
check_no_file() { [[ ! -e "$1" ]] || ok "$2 (still there: $1)"; }
check_file()    { [[ -e "$1" ]] || ok "$2 (missing $1)"; }
check_matches() { [[ "$2" =~ $1 ]] || ok "$3 (pattern [$1] does not match [$2])"; }
check_not_contains() {
  case "$2" in
    *"$1"*) ok "$3 (unexpected [$1] in: $2)" ;;
  esac
  return 0
}

# ── 沙箱 ──────────────────────────────────────────────────────────────────
init_shims() {
  cat >"$SHIM_DIR/systemctl" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
state="${FAKE_STATE:?}"
args=()
for a in "$@"; do
  [[ "$a" == "--user" ]] || args+=("$a")
done
verb="${args[0]:-}"
case "$verb" in
  is-active)
    if [[ "$(cat "$state/active" 2>/dev/null)" == "active" ]]; then echo active; exit 0; fi
    echo inactive; exit 3 ;;
  show) cat "$state/mainpid"; exit 0 ;;
  *) exit 0 ;;
esac
SHIM

  cat >"$SHIM_DIR/curl" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
[[ "$(cat "${FAKE_STATE:?}/active" 2>/dev/null)" == "active" ]] || exit 7
printf '{"authenticated":false}\n'
SHIM

  # 分离路径只记录被调过：真的起 transient unit / 真 setsid 会把测试跑成两份。
  cat >"$SHIM_DIR/systemd-run" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
printf 'systemd-run %s\n' "$*" >>"${FAKE_STATE:?}/detach-calls"
exit "${FAKE_SYSTEMD_RUN_RC:-1}"
SHIM

  cat >"$SHIM_DIR/setsid" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
printf 'setsid %s\n' "$*" >>"${FAKE_STATE:?}/detach-calls"
exit 0
SHIM

  cat >"$SHIM_DIR/cargo" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
if [[ "${FAKE_CARGO_FAIL:-0}" == "1" ]]; then
  printf 'error: could not compile `peco-daemon`\n' >&2
  exit 101
fi
mkdir -p "${FAKE_REPO:?}/target/release"
cp /bin/sleep "$FAKE_REPO/target/release/peco-daemon"
chmod +x "$FAKE_REPO/target/release/peco-daemon"
: >"${FAKE_STATE:?}/cargo-ran"
exit 0
SHIM

  # 假 deploy：只记录自己被哪个子命令调过，并按「装/重启成功」的样子起进程。
  cat >"$FAKE_REPO/scripts/deploy-daemon.sh" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
state="${FAKE_STATE:?}"
cmd="${1:-}"
kill_daemon() {
  local pid bin exe
  pid="$(cat "$state/mainpid" 2>/dev/null || true)"
  bin="${PECO_DAEMON_BIN:?}"
  [[ -n "$pid" && "$pid" != "0" ]] || return 0
  exe="$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)"
  exe="${exe% (deleted)}"
  [[ "$exe" == "$bin" ]] || return 0
  kill "$pid" 2>/dev/null || true
}
case "$cmd" in
  _parse-home)
    [[ -f "${2:-}" ]] || { printf 'config source not found: %s\n' "${2:-}"; exit 1; }
    printf '.peco-daemon\n'
    exit 0 ;;
  restart|install)
    printf '%s\n' "$*" >>"$state/deploy-calls"
    # 真 deploy 的 restart 一个参数都不收（收到就 die "unknown option for restart: ..."）。
    # 假 deploy 不比真契约宽松：否则透传层的 bug 在这里一路绿灯。
    if [[ "$cmd" == "restart" && $# -gt 1 ]]; then
      printf 'unknown option for restart: %s\n' "$2"
      exit 1
    fi
    # 真 deploy 的输出带 ANSI 颜色码；restart.log 落盘前必须剥掉。
    printf '\033[0;32m  [INFO]\033[0m fake deploy %s\n' "$*"
    if [[ "${FAKE_DEPLOY_SLEEP:-0}" != "0" ]]; then sleep "$FAKE_DEPLOY_SLEEP"; fi
    if [[ "${FAKE_DEPLOY_FAIL:-0}" == "1" ]]; then
      printf 'simulated deploy failure\n' >&2
      exit 1
    fi
    bin="${PECO_DAEMON_BIN:?}"
    if [[ "$cmd" == "install" ]]; then
      cp "${FAKE_REPO:?}/target/release/peco-daemon" "$bin"
      chmod 755 "$bin"
      # 模拟「装到一半写坏」：路径对、进程也起来了，唯独内容不是刚编出来的那个。
      if [[ "${FAKE_DEPLOY_CORRUPT:-0}" == "1" ]]; then
        printf 'x' >>"$bin"
      fi
    fi
    kill_daemon
    "$bin" 300 >/dev/null 2>&1 &
    echo $! >"$state/mainpid"
    echo active >"$state/active"
    # 「md5 对、inode 错」：进程已从旧 inode 起来，$BIN 随即被同内容的新文件替换。
    if [[ "${FAKE_DEPLOY_STALE_EXE:-0}" == "1" ]]; then
      cp "$bin" "$bin.replaced"
      mv "$bin.replaced" "$bin"
    fi
    # 真 daemon 启动后会把投递成功的 boot 消息删掉（FAKE_DEPLOY_KEEP_BOOT=1 模拟没送到）。
    if [[ "${FAKE_DEPLOY_KEEP_BOOT:-0}" != "1" ]]; then
      rm -f "${PECO_DAEMON_HOME:-$HOME/.peco-daemon}"/boot/*.md 2>/dev/null || true
    fi
    exit 0 ;;
  *)
    printf 'unexpected deploy subcommand: %s\n' "$*"
    exit 9 ;;
esac
SHIM

  chmod +x "$SHIM_DIR"/* "$FAKE_REPO/scripts/deploy-daemon.sh"
}

sandbox_new() {
  cleanup_sandbox
  SANDBOX="$(mktemp -d /tmp/peco-restart-test.XXXXXX)"
  FAKE_HOME="$SANDBOX/home"
  FAKE_REPO="$SANDBOX/repo"
  SHIM_DIR="$SANDBOX/bin"
  UNIT="$FAKE_HOME/.config/systemd/user/peco-daemon.service"
  mkdir -p "$FAKE_HOME/.config/systemd/user" "$FAKE_HOME/.local/bin" "$SHIM_DIR" \
    "$SANDBOX/state" "$SANDBOX/cwd" "$FAKE_REPO/scripts" \
    "$FAKE_REPO/crates/peco-daemon/src" "$FAKE_REPO/target/release"
  cp "$SCRIPT_SRC" "$FAKE_REPO/scripts/restart-daemon.sh"
  printf 'pub const HOME_DIR_NAME: &str = ".peco-daemon";\n' \
    >"$FAKE_REPO/crates/peco-daemon/src/config.rs"
  cat >"$UNIT" <<'UNITEOF'
[Unit]
Description=fake peco-daemon

[Service]
ExecStart=%h/.local/bin/peco-daemon
Restart=on-failure

[Install]
WantedBy=default.target
UNITEOF
  # 与真机同形：0.0.0.0 监听 + 证书/私钥成对配齐 → 探针必须是 https 回环。
  mkdir -p "$FAKE_HOME/.peco-daemon"
  cat >"$FAKE_HOME/.peco-daemon/daemon.toml" <<'TOMLEOF'
[daemon]
bind_addr = "0.0.0.0:6971"
tls_cert = "tls/cert.pem"
tls_key = "tls/key.pem"
TOMLEOF
  echo inactive >"$SANDBOX/state/active"
  echo 0 >"$SANDBOX/state/mainpid"
  init_shims
}

install_release_elf() {
  cp /bin/sleep "$FAKE_REPO/target/release/peco-daemon"
  chmod +x "$FAKE_REPO/target/release/peco-daemon"
}

install_current_elf() {
  cp /bin/sleep "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
}

# run_script [VAR=value ...] -- <脚本参数...>
run_script() {
  local envs=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    envs+=("$1")
    shift
  done
  if [[ "${1:-}" == "--" ]]; then shift; fi
  (
    cd "$SANDBOX/cwd" || exit 99
    env -i \
      HOME="$FAKE_HOME" \
      USER=peco-test \
      TERM=dumb \
      PATH="$SHIM_DIR:/usr/local/bin:/usr/bin:/bin" \
      FAKE_STATE="$SANDBOX/state" \
      FAKE_REPO="$FAKE_REPO" \
      "${envs[@]}" \
      bash "$FAKE_REPO/scripts/restart-daemon.sh" "$@"
  )
}

deploy_calls() { cat "$SANDBOX/state/deploy-calls" 2>/dev/null || true; }
restart_log()  { cat "$FAKE_HOME/.peco-daemon/logs/restart.log" 2>/dev/null || true; }

# ── 用例 ──────────────────────────────────────────────────────────────────

# R1：dry-run 零副作用，且计划里的路径与真机一致（数据根 / 二进制 / 探针）。
dry_run_is_side_effect_free() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script -- --dry-run --todo "重启后跑门禁" 2>&1)"
  rc=$?
  check_eq 0 "$rc" "dry-run 应返回 0：$out"
  check_contains "$FAKE_HOME/.peco-daemon" "$out" "应打印数据根"
  check_contains "$FAKE_HOME/.local/bin/peco-daemon" "$out" "二进制应取自 unit 的 ExecStart"
  check_contains "https://127.0.0.1:6971/api/auth/status" "$out" \
    "探针应是 https 回环（0.0.0.0 + 证书成对）"
  check_contains "$FAKE_HOME/.peco-daemon/boot/peco.md" "$out" "应打印目标文件名"
  check_contains "deploy-daemon.sh restart" "$out" "md5 相同时计划应是 restart"

  # 零副作用：日志目录、锁、boot 文件、编译、deploy 调用一个都不许发生。
  check_no_file "$FAKE_HOME/.peco-daemon/logs" "dry-run 不得建日志/锁目录"
  check_no_file "$FAKE_HOME/.peco-daemon/boot" "dry-run 不得建 boot 目录"
  check_no_file "$SANDBOX/state/cargo-ran" "dry-run 不得编译"
  check_eq "" "$(deploy_calls)" "dry-run 不得调用 deploy"

  # 没有 TLS 配置时探针必须退回 http。
  rm -f "$FAKE_HOME/.peco-daemon/daemon.toml"
  out="$(run_script -- --dry-run 2>&1)"
  check_contains "http://127.0.0.1:6971/api/auth/status" "$out" "无证书时应走明文探针"
}

# R2：md5 相同 → 只 restart，不复制（复制会 ETXTBSY）。
identical_md5_takes_restart() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 0 "$rc" "应成功：$out"
  check_eq "restart" "$(deploy_calls)" "md5 相同时只该调 deploy restart"
  check_contains "=== restart OK" "$(restart_log)" "日志结尾必须有 OK 标记"
  check_contains "already matches" "$(restart_log)" "应说明为什么不停服不复制"
}

# R3：md5 不同 → 交给 deploy install --no-build（备份/回滚/健康检查都在那边）。
different_md5_takes_install() {
  install_release_elf
  cp /bin/true "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
  local out rc
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 0 "$rc" "应成功：$out"
  check_eq "install --no-build" "$(deploy_calls)" "md5 不同时该走 install --no-build"
  check_eq "$(md5sum "$FAKE_REPO/target/release/peco-daemon" | awk '{print $1}')" \
    "$(md5sum "$FAKE_HOME/.local/bin/peco-daemon" | awk '{print $1}')" \
    "装完后运行中的二进制应等于 release 产物"
  check_contains "=== restart OK" "$(restart_log)" "日志结尾必须有 OK 标记"
}

# R4：编译失败 → 退出 1，旧服一个字节都没动，deploy 一次都没被调。
build_failure_leaves_the_service_alone() {
  install_release_elf
  cp /bin/true "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
  local before out rc
  before="$(md5sum "$FAKE_HOME/.local/bin/peco-daemon" | awk '{print $1}')"
  out="$(run_script FAKE_CARGO_FAIL=1 -- --foreground 2>&1)"
  rc=$?
  check_eq 1 "$rc" "编译失败必须退出 1：$out"
  check_eq "" "$(deploy_calls)" "编译失败不得停服/装二进制"
  check_eq "$before" "$(md5sum "$FAKE_HOME/.local/bin/peco-daemon" | awk '{print $1}')" \
    "编译失败不得改动已装的二进制"
  check_contains "=== restart FAILED build failed" "$(restart_log)" "日志必须写清编译失败"
}

# R5：活锁挡住第二次重启；持有者消失的锁自动清掉。
lock_blocks_and_stale_lock_recovers() {
  install_release_elf
  install_current_elf
  mkdir -p "$FAKE_HOME/.peco-daemon/logs/restart.lock.d"
  sleep 30 &
  local holder=$!
  printf '%s' "$holder" >"$FAKE_HOME/.peco-daemon/logs/restart.lock.d/pid"

  local out rc
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 1 "$rc" "活锁存在时必须退出 1：$out"
  check_contains "another restart is already running" "$out" "报错应说明已有重启在跑"
  check_contains "$holder" "$out" "报错应带上持有者 pid"
  check_eq "" "$(deploy_calls)" "活锁挡住时不得动服务"

  kill "$holder" 2>/dev/null
  wait "$holder" 2>/dev/null
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 0 "$rc" "持有者消失后应清锁继续：$out"
  check_contains "clearing stale restart lock" "$(restart_log)" "应说明清了僵尸锁"
  check_no_file "$FAKE_HOME/.peco-daemon/logs/restart.lock.d" "收尾必须释放自己的锁"
}

# R6：boot 消息落在 <home>/boot/<target>.md；--no-restart 时只编译不投递。
boot_message_is_queued() {
  install_release_elf
  install_current_elf
  local out rc

  out="$(run_script -- --foreground --no-restart --todo "重启后跑门禁" --target ws_demo 2>&1)"
  rc=$?
  check_eq 0 "$rc" "--no-restart 应成功：$out"
  check_eq "" "$(deploy_calls)" "--no-restart 不得调用 deploy"
  check_file "$FAKE_HOME/.peco-daemon/boot/ws_demo.md" "应写出 boot 消息"
  check_eq "重启后跑门禁" "$(cat "$FAKE_HOME/.peco-daemon/boot/ws_demo.md")" "消息正文应原样落盘"
  check_contains "stays queued" "$(restart_log)" "应说明消息排队到下次启动"

  out="$(run_script -- --foreground --todo-file "$FAKE_HOME/msg.md" 2>&1)"
  rc=$?
  check_ne 0 "$rc" "todo 文件不存在时必须失败：$out"

  printf '跑一遍门禁\n' >"$FAKE_HOME/msg.md"
  out="$(run_script -- --foreground --todo-file "$FAKE_HOME/msg.md" 2>&1)"
  rc=$?
  check_eq 0 "$rc" "带 todo-file 的重启应成功：$out"
  check_no_file "$FAKE_HOME/.peco-daemon/boot/peco.md" "daemon 消费后消息应消失"
  check_contains "boot message delivered" "$(restart_log)" "应说明消息已被消费"
}

# R8：收件人不存在必须在停服前拦住 —— 抄错一个字符的 ws_id 会让 daemon 永远投不出
# 这条消息，而操作者看到的是一次成功的重启。
boot_target_must_exist_in_the_db() {
  install_release_elf
  install_current_elf
  local db="$FAKE_HOME/.peco-daemon/peco.db" out rc
  python3 - "$db" <<'DBEOF'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
c.execute("CREATE TABLE workspaces (id TEXT PRIMARY KEY, deleted_at TEXT, work_dir TEXT)")
c.execute("CREATE TABLE conversations (id TEXT PRIMARY KEY)")
c.execute("INSERT INTO workspaces VALUES ('ws_0123456789abcdef00000000000001',NULL,'/tmp')")
c.execute("INSERT INTO workspaces VALUES ('ws_7777777777abcdef00000000000002','2026-01-01','/tmp')")
c.commit()
DBEOF

  out="$(run_script -- --foreground --no-restart --todo "续作" --target ws_0123456789abcdef00000000000001 2>&1)"
  rc=$?
  check_eq 0 "$rc" "库里存在的空间应放行：$out"

  out="$(run_script -- --foreground --no-restart --todo "续作" --target ws_0123456789abcdef0000000000000 2>&1)"
  rc=$?
  check_ne 0 "$rc" "少一个字符的 ws_id 必须失败：$out"
  check_contains "did you mean ws_0123456789abcdef00000000000001" "$out" "必须把真 id 交回去"
  check_no_file "$FAKE_HOME/.peco-daemon/boot/ws_0123456789abcdef0000000000000.md" "拦下时不得为坏 target 留下 boot 文件"

  out="$(run_script -- --foreground --no-restart --todo "续作" --target ws_7777777777abcdef00000000000002 2>&1)"
  rc=$?
  check_ne 0 "$rc" "回收站里的空间必须失败：$out"
  check_contains "recycle bin" "$out" "应说明是回收站导致"

  out="$(run_script -- --foreground --no-restart --todo "续作" --target peco 2>&1)"
  rc=$?
  check_eq 0 "$rc" "保留空间不查库（首启时还没有行）：$out"
}

# R7：上游说装好了，但跑的不是 release 产物 → 自证必须失败（服务还在跑，故退出码 1）。
self_check_catches_a_wrong_binary() {
  install_release_elf
  cp /bin/true "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
  local out rc
  out="$(run_script FAKE_DEPLOY_CORRUPT=1 -- --foreground 2>&1)"
  rc=$?
  check_eq 1 "$rc" "自证失败必须退出 1（旧服仍在跑）：$out"
  check_contains "=== restart FAILED self-check failed" "$(restart_log)" \
    "日志必须写清自证失败"
  check_contains "expected" "$(restart_log)" "结论应带上期望值"
}

# R5：失败路径上删掉本次写的 boot 消息 —— 没有重启，这条消息已失去上下文。
boot_message_is_dropped_when_the_restart_fails() {
  install_release_elf
  install_current_elf
  local boot="$FAKE_HOME/.peco-daemon/boot/peco.md" out rc

  out="$(run_script FAKE_CARGO_FAIL=1 -- --foreground --todo "重启后跑门禁" 2>&1)"
  rc=$?
  check_ne 0 "$rc" "编译失败应失败：$out"
  check_no_file "$boot" "编译失败时 boot 消息必须删掉（否则会被下一次无关启动投递）"
  check_contains "boot message dropped" "$(restart_log)" "删掉时必须记一行"

  out="$(run_script FAKE_DEPLOY_FAIL=1 -- --foreground --todo "重启后跑门禁" 2>&1)"
  rc=$?
  check_ne 0 "$rc" "deploy 失败应失败：$out"
  check_no_file "$boot" "deploy 失败时 boot 消息必须删掉"

  # 自证失败：daemon 没消费掉（没送到），消息仍在队列里，也必须删掉。
  # 先换一份不同的 $BIN，让这一轮走 install（corrupt 只作用在装二进制那条路径上）。
  cp /bin/true "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
  out="$(run_script FAKE_DEPLOY_CORRUPT=1 FAKE_DEPLOY_KEEP_BOOT=1 \
    -- --foreground --todo "重启后跑门禁" 2>&1)"
  rc=$?
  check_ne 0 "$rc" "自证失败应失败：$out"
  check_no_file "$boot" "自证失败时 boot 消息必须删掉"
  check_contains "=== restart FAILED self-check failed" "$(restart_log)" "日志应写清自证失败"
}

# R5：restart.log 是被 grep 的运维数据，deploy 的颜色码不得落盘。
restart_log_has_no_ansi() {
  install_release_elf
  install_current_elf
  local log="$FAKE_HOME/.peco-daemon/logs/restart.log" out rc
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 0 "$rc" "应成功：$out"
  check_contains "fake deploy restart" "$(restart_log)" "deploy 的输出应进日志"
  check_eq "0" "$(LC_ALL=C grep -c $'\x1b' "$log" || true)" "restart.log 不得含 ANSI 颜色码"
}

# R2：默认前台同步 —— 只有前台才能把失败交回调用方；分离会让退出码恒为 0。
foreground_is_the_default_and_reports_the_result() {
  install_release_elf
  install_current_elf
  printf '0::/user.slice/user-1000.slice/session-1.scope\n' >"$SANDBOX/cgroup-outside"
  local out rc
  out="$(run_script PECO_DAEMON_SELF_CGROUP="$SANDBOX/cgroup-outside" FAKE_DEPLOY_FAIL=1 -- 2>&1)"
  rc=$?
  check_ne 0 "$rc" "不在 cgroup 内且没给 --detach 时必须前台同步、退出码非 0：$out"
  check_eq "restart" "$(deploy_calls)" "应真的走到 deploy restart"
  check_no_file "$SANDBOX/state/detach-calls" "默认不得分离"
  check_contains "=== restart FAILED" "$(restart_log)" "失败结论必须落盘"
}

# R2：调用者在目标 cgroup 内 + systemd-run 不可用 → 拒绝执行，绝不 setsid 硬跑。
in_cgroup_without_systemd_run_refuses() {
  install_release_elf
  install_current_elf
  local cgroup="$SANDBOX/cgroup-service" out rc
  printf '0::/user.slice/user-1000.slice/user@1000.service/peco-daemon.service\n' >"$cgroup"
  out="$(run_script PECO_DAEMON_SELF_CGROUP="$cgroup" FAKE_SYSTEMD_RUN_RC=1 -- 2>&1)"
  rc=$?
  check_eq 1 "$rc" "必须拒绝并退出 1：$out"
  check_contains "refusing to detach" "$out" "应明确拒绝"
  check_contains "setsid does not leave a cgroup" "$out" "应说明为什么不能用 setsid"
  check_contains "by hand" "$out" "应给出手工步骤"
  check_eq "" "$(deploy_calls)" "拒绝时不得动服务"
  check_not_contains "setsid" "$(cat "$SANDBOX/state/detach-calls" 2>/dev/null || true)" \
    "拒绝路径不得退回 setsid"
}

# R2：同一现场但 systemd-run 可用 → 排队，退出码 0 只表示已排队。
in_cgroup_queues_via_systemd_run() {
  install_release_elf
  install_current_elf
  local cgroup="$SANDBOX/cgroup-service" out rc
  printf '0::/user.slice/user-1000.slice/user@1000.service/peco-daemon.service\n' >"$cgroup"
  out="$(run_script PECO_DAEMON_SELF_CGROUP="$cgroup" FAKE_SYSTEMD_RUN_RC=0 -- 2>&1)"
  rc=$?
  check_eq 0 "$rc" "排队应返回 0：$out"
  check_contains "queued" "$out" "应说明已排队"
  check_contains "exit 0 means queued" "$out" "不得声称 0 = 成功"
  check_contains "--collect" "$(cat "$SANDBOX/state/detach-calls")" "应交给 transient unit"
  check_eq "" "$(deploy_calls)" "排队后本进程不得自己动服务"
}

# R2：不在 cgroup 内（--detach）且 systemd-run 不可用 → setsid 可用。
detach_outside_cgroup_falls_back_to_setsid() {
  install_release_elf
  install_current_elf
  printf '0::/user.slice/user-1000.slice/session-1.scope\n' >"$SANDBOX/cgroup-outside"
  local out rc
  out="$(run_script PECO_DAEMON_SELF_CGROUP="$SANDBOX/cgroup-outside" FAKE_SYSTEMD_RUN_RC=1 \
    -- --detach 2>&1)"
  rc=$?
  check_eq 0 "$rc" "--detach 排队应返回 0：$out"
  check_contains "queued as pid" "$out" "应说明已排队并给出 pid"
  check_contains "exit 0 means queued" "$out" "不得声称 0 = 成功"
  check_contains "setsid" "$(cat "$SANDBOX/state/detach-calls")" "不在 cgroup 内才允许 setsid"
  check_eq "" "$(deploy_calls)" "排队后本进程不得自己动服务"
}

# R2：结论标记带 pid，并发 worker 的结论才不会互相冒充。
marker_carries_the_worker_pid() {
  install_release_elf
  install_current_elf
  local out rc log
  out="$(run_script -- --foreground 2>&1)"
  rc=$?
  check_eq 0 "$rc" "应成功：$out"
  log="$(restart_log)"
  check_matches '=== restart OK [^ ]+ \(pid [0-9]+\) ===' "$log" "OK 标记必须带 pid"
  out="$(run_script FAKE_DEPLOY_FAIL=1 -- --foreground 2>&1)"
  log="$(restart_log)"
  check_matches '=== restart FAILED [^(]+\(pid [0-9]+\) ===' "$log" "FAILED 标记必须带 pid"
}

# R3：md5 相同、探针也通，但进程跑的是被替换掉的旧 inode —— 旧实现比路径字符串会放过它。
self_check_rejects_a_replaced_inode() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script FAKE_DEPLOY_STALE_EXE=1 -- --foreground 2>&1)"
  rc=$?
  check_eq 1 "$rc" "md5 相同但进程跑的是旧 inode 时必须判红：$out"
  check_contains "=== restart FAILED self-check failed" "$(restart_log)" "日志必须写清自证失败"
  check_contains "runs inode" "$(restart_log)" "结论应指出 inode 不一致"
}

# R4：--stop-timeout 已删；--deploy-timeout 是整段 deploy 的预算，超时按失败收尾。
deploy_timeout_is_budgeted_and_stop_timeout_is_gone() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script -- --dry-run --stop-timeout 30 2>&1)"
  rc=$?
  check_ne 0 "$rc" "--stop-timeout 必须被拒（它把停服预算说得像唯一的时间上限）：$out"
  check_contains "unknown option: --stop-timeout" "$out" "应报未知选项"

  # 0 在 timeout(1) 里是「不限时」，与 --ready-timeout 0 的「立刻放弃」相反，只能拒。
  out="$(run_script -- --dry-run --deploy-timeout 0 2>&1)"
  rc=$?
  check_ne 0 "$rc" "--deploy-timeout 0 必须被拒：$out"
  check_contains "no limit" "$out" "报错应说清 0 在 timeout(1) 里是不限时"
  check_contains "--deploy-timeout" "$out" "报错应指向那个开关"

  out="$(run_script FAKE_DEPLOY_SLEEP=3 -- --foreground --deploy-timeout 1 2>&1)"
  rc=$?
  check_ne 0 "$rc" "deploy 超出预算必须失败：$out"
  check_contains "deploy-timeout 1s" "$(restart_log)" "日志应写清超时预算"
  check_contains "=== restart FAILED" "$(restart_log)" "超时也要留下结论标记"
}

# R4：--service 只该指向自己的 daemon；保护端口不接管；两者都要 --allow-foreign-service 才放行。
service_and_port_guards() {
  install_release_elf
  install_current_elf
  local out rc p
  # 别人的 unit：ExecStart 不是 peco-daemon
  cat >"$UNIT" <<'UNITEOF'
[Unit]
Description=foreign

[Service]
ExecStart=/usr/bin/other-daemon

[Install]
WantedBy=default.target
UNITEOF
  out="$(run_script -- --dry-run 2>&1)"
  rc=$?
  check_ne 0 "$rc" "ExecStart 不是 peco-daemon 必须拒绝：$out"
  check_contains "not peco-daemon" "$out" "报错应说清身份不符"
  check_contains "--allow-foreign-service" "$out" "报错应给出放行开关"
  out="$(run_script -- --dry-run --allow-foreign-service 2>&1)"
  rc=$?
  check_eq 0 "$rc" "--allow-foreign-service 应放行：$out"

  # unit 根本没装：没有可分重启的服务，必须在编译/停服之前失败
  rm -f "$UNIT"
  out="$(run_script -- --dry-run 2>&1)"
  rc=$?
  check_ne 0 "$rc" "unit 未安装时必须拒绝：$out"
  check_contains "not installed" "$out" "报错应说清 unit 不存在"
  check_contains "--allow-foreign-service" "$out" "报错应给出放行开关"

  # 保护端口
  cat >"$UNIT" <<'UNITEOF'
[Unit]
Description=fake peco-daemon

[Service]
ExecStart=%h/.local/bin/peco-daemon

[Install]
WantedBy=default.target
UNITEOF
  for p in 9227 6969 6970 9233; do
    out="$(run_script -- --dry-run --port "$p" 2>&1)"
    rc=$?
    check_ne 0 "$rc" "--port $p 必须被拒：$out"
    check_contains "belongs to an existing service" "$out" "--port $p 的报错应说清原因"
  done
  out="$(run_script -- --dry-run --port 9227 --allow-foreign-service 2>&1)"
  rc=$?
  check_eq 0 "$rc" "--allow-foreign-service 应放行保护端口：$out"
}

# R4：--todo 不收空串；--target 不收文件名（后缀由脚本拼）。
todo_and_target_are_validated() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script -- --dry-run --todo "" 2>&1)"
  rc=$?
  check_ne 0 "$rc" "--todo '' 必须报错：$out"
  check_contains "--todo must not be empty" "$out" "报错应指向空消息"

  out="$(run_script -- --dry-run --todo "   " 2>&1)"
  rc=$?
  check_ne 0 "$rc" "全空白的 --todo 也必须报错：$out"

  out="$(run_script -- --dry-run --todo "跑门禁" --target peco.md 2>&1)"
  rc=$?
  check_ne 0 "$rc" "--target 带 .md 必须报错：$out"
  check_contains "drop the .md" "$out" "报错应说明文件名由脚本拼"
}

# R4：--takeover / --allow-home-change 要透传给 deploy install（回滚/健康检查在那边）。
takeover_and_home_change_are_forwarded_to_install() {
  install_release_elf
  cp /bin/true "$FAKE_HOME/.local/bin/peco-daemon"
  chmod +x "$FAKE_HOME/.local/bin/peco-daemon"
  local out rc
  out="$(run_script -- --foreground --takeover --allow-home-change 2>&1)"
  rc=$?
  check_eq 0 "$rc" "应成功：$out"
  check_eq "install --no-build --takeover --allow-home-change" "$(deploy_calls)" \
    "两个开关应原样透传给 deploy install"
}

# R4：md5 相同的默认分叉是 deploy restart，而 restart 不收任何参数；
# 无条件透传会让这条默认路径必然被参数校验拒掉。
takeover_flags_are_not_forwarded_to_restart() {
  install_release_elf
  install_current_elf
  local out rc
  out="$(run_script -- --foreground --takeover --allow-home-change 2>&1)"
  rc=$?
  check_eq 0 "$rc" "md5 相同的默认分叉必须成功（restart 不收任何参数）：$out"
  check_eq "restart" "$(deploy_calls)" "restart 分支不得带上 --takeover / --allow-home-change"
  check_not_contains "unknown option for restart" "$out" "restart 不该被参数拒绝"
}

ALL_TESTS=(
  dry_run_is_side_effect_free
  identical_md5_takes_restart
  different_md5_takes_install
  build_failure_leaves_the_service_alone
  lock_blocks_and_stale_lock_recovers
  boot_message_is_queued
  self_check_catches_a_wrong_binary
  boot_message_is_dropped_when_the_restart_fails
  restart_log_has_no_ansi
  foreground_is_the_default_and_reports_the_result
  in_cgroup_without_systemd_run_refuses
  in_cgroup_queues_via_systemd_run
  detach_outside_cgroup_falls_back_to_setsid
  marker_carries_the_worker_pid
  self_check_rejects_a_replaced_inode
  deploy_timeout_is_budgeted_and_stop_timeout_is_gone
  service_and_port_guards
  todo_and_target_are_validated
  boot_target_must_exist_in_the_db
  takeover_and_home_change_are_forwarded_to_install
  takeover_flags_are_not_forwarded_to_restart
)

for test_name in "${ALL_TESTS[@]}"; do
  if [[ -n "$FILTER" && "$test_name" != *"$FILTER"* ]]; then
    continue
  fi
  CURRENT="$test_name"
  CASE_FAILS=0
  sandbox_new
  if [[ "$FAKE_HOME" == "$HOME" ]]; then
    printf 'refusing to run: fake HOME collides with the real one\n' >&2
    exit 2
  fi
  "$test_name"
  if [[ "$CASE_FAILS" -eq 0 ]]; then
    printf 'ok   %s\n' "$test_name"
    TESTS_OK=$((TESTS_OK + 1))
  else
    printf 'FAIL %s\n' "$test_name"
    TESTS_FAILED=$((TESTS_FAILED + 1))
    FAILED_NAMES+=("$test_name")
  fi
done

printf '\n%s passed, %s failed\n' "$TESTS_OK" "$TESTS_FAILED"
if [[ "$TESTS_FAILED" -gt 0 ]]; then
  printf 'failed: %s\n' "${FAILED_NAMES[*]}"
  exit 1
fi
