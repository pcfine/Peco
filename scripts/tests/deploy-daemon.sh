#!/usr/bin/env bash
# ============================================================================
# scripts/deploy-daemon.sh 的行为测试
# ============================================================================
# 全部用例跑在「假 HOME + 假 repo + PATH shim」里：
#   - 真实的 systemd / ss / curl / cargo / npm / loginctl 都被 shim 顶掉，
#     一条 systemctl 也不会漏到机器上；
#   - HOME 指向临时目录，repo 是临时目录里的一份脚本副本，任何 rm -rf 都落在
#     临时目录内；
#   - 用例只断言脚本的可判定行为（退出码、unit 内容、文件是否还在）。
#
# 用法: bash scripts/tests/deploy-daemon.sh [用例名过滤子串]
# ============================================================================

set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPT_SRC="$(cd "$HERE/../.." && pwd)/scripts/deploy-daemon.sh"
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
    # systemctl shim 会真的从 $BIN 起一个进程（供 /proc/<pid>/exe 校验），收掉它。
    local pid exe
    pid="$(cat "$SANDBOX/systemd/mainpid" 2>/dev/null || true)"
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
ok()   { CASE_FAILS=$((CASE_FAILS + 1)); printf '    x %s: %s\n' "$CURRENT" "$1"; }
check_eq() { [[ "$1" == "$2" ]] || ok "$3 (expected [$1], got [$2])"; }
check_ne() { [[ "$1" != "$2" ]] || ok "$3 (both [$1])"; }
check_contains() {
  case "$2" in
    *"$1"*) return 0 ;;
  esac
  ok "$3 (missing [$1] in: $2)"
}
check_not_contains() {
  case "$2" in
    *"$1"*) ok "$3 (unexpected [$1] in: $2)" ; return 0 ;;
  esac
  return 0
}
check_file()    { [[ -e "$1" ]] || ok "$2 (missing $1)"; }
check_no_file() { [[ ! -e "$1" ]] || ok "$2 (still there: $1)"; }
check_matches() { [[ "$2" =~ $1 ]] || ok "$3 (pattern [$1] does not match [$2])"; }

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
has_value=0
for a in "${args[@]:1}"; do
  [[ "$a" == "--value" ]] && has_value=1
done
# 只杀「确实是从 $BIN 起来的」那个 pid：mainpid 文件在测试里会被写成 4242 之类的
# 假值，kill 0 会 SIGTERM 整个进程组（把这个测试跑挂）。
kill_daemon() {
  local pid bin exe
  pid="$(cat "$state/mainpid" 2>/dev/null || true)"
  bin="${PECO_DAEMON_BIN:-$HOME/.local/bin/peco-daemon}"
  [[ -n "$pid" && "$pid" != "0" ]] || return 0
  exe="$(readlink -f "/proc/$pid/exe" 2>/dev/null || true)"
  exe="${exe% (deleted)}"
  [[ "$exe" == "$bin" ]] || return 0
  kill "$pid" 2>/dev/null || true
}

case "$verb" in
  is-active)
    if [[ "$(cat "$state/active" 2>/dev/null)" == "active" ]]; then
      echo active; exit 0
    fi
    echo inactive; exit 3 ;;
  is-enabled)
    if [[ "$(cat "$state/enabled" 2>/dev/null)" == "enabled" ]]; then
      echo enabled; exit 0
    fi
    echo disabled; exit 1 ;;
  show)
    if [[ "$has_value" == "1" ]]; then
      cat "$state/mainpid"; exit 0
    fi
    printf 'MainPID=%s\nActiveState=%s\nSubState=running\nNRestarts=0\n' \
      "$(cat "$state/mainpid")" "$(cat "$state/active")"
    exit 0 ;;
  disable|stop)
    kill_daemon
    echo inactive >"$state/active"
    echo 0 >"$state/mainpid"
    exit 0 ;;
  enable)
    echo enabled >"$state/enabled"; exit 0 ;;
  start|restart)
    echo enabled >"$state/enabled"
    echo active >"$state/active"
    bin="${PECO_DAEMON_BIN:-$HOME/.local/bin/peco-daemon}"
    kill_daemon
    # 「起来了但探针不通」：用例先插旗，这一次 restart 消费掉它，之后的 restart
    # （回滚换回旧二进制）恢复健康 —— 与真实情况同形。
    if [[ -e "$state/unhealthy-next-start" ]]; then
      rm -f "$state/unhealthy-next-start"
      : >"$state/unhealthy"
    else
      rm -f "$state/unhealthy"
    fi
    # 「装进去的不是新二进制」：让 $BIN 与服务要跑的 release 产物不一致。
    if [[ -e "$state/corrupt-binary" && -f "$bin" ]]; then
      printf 'x' >>"$bin"
      rm -f "$state/corrupt-binary"
    fi
    if [[ -x "$bin" ]]; then
      # 真 ELF 从 $BIN 起：/proc/<MainPID>/exe 才会指向 $BIN。
      "$bin" 300 >/dev/null 2>&1 &
      echo $! >"$state/mainpid"
    else
      echo 4242 >"$state/mainpid"
    fi
    # 「md5 对、inode 错」：进程已从旧 inode 起来，$BIN 随即被同内容的新文件替换。
    # 这正是「服务 active + 探针通 + md5 相同，但新代码一行没生效」的假绿灯。
    if [[ -e "$state/stale-exe" && -f "$bin" ]]; then
      cp "$bin" "$bin.replaced"
      mv "$bin.replaced" "$bin"
      rm -f "$state/stale-exe"
    fi
    exit 0 ;;
  status)
    echo "fake systemctl status"; exit 0 ;;
  *)
    exit 0 ;;
esac
SHIM

  cat >"$SHIM_DIR/loginctl" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
echo yes
SHIM

  cat >"$SHIM_DIR/journalctl" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
exit 0
SHIM

  cat >"$SHIM_DIR/ss" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
cat "${FAKE_SS:?}"
SHIM

  # 假 daemon：数据根只由 unit 里的 PECO_HOME 决定 —— 与真 daemon 一致，
  # 于是「脚本偷偷换了数据根」与「daemon 真的在新空库上起来」分得开。
  cat >"$SHIM_DIR/curl" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
state="${FAKE_STATE:?}"
[[ "$(cat "$state/active" 2>/dev/null)" == "active" ]] || exit 7
# 服务起来了但接口不通：新二进制最可能的失败形态，wait_healthy 必须在此失败。
if [[ -e "$state/unhealthy" ]]; then exit 7; fi
home=""
if [[ -f "${FAKE_UNIT:?}" ]]; then
  home="$(sed -nE 's/^Environment="PECO_HOME=(.*)"$/\1/p' "$FAKE_UNIT" | tail -n 1)"
fi
if [[ -n "${FAKE_WORK_DIR_OVERRIDE:-}" ]]; then
  work_dir="$FAKE_WORK_DIR_OVERRIDE"
elif [[ -n "$home" ]]; then
  work_dir="$home/spaces/peco/work"
else
  work_dir="$HOME/.peco-daemon/spaces/peco/work"
fi
printf '{"work_dir":"%s"}\n' "$work_dir"
SHIM

  cat >"$SHIM_DIR/cargo" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
mkdir -p "${FAKE_REPO:?}/target/release"
# 必须是真 ELF：脚本的 /proc/<pid>/exe 指向解释器，verify_running_binary 就没法
# 用「exe == $BIN」证明「跑的是装进去的那个文件」。
cp /bin/sleep "$FAKE_REPO/target/release/peco-daemon"
chmod +x "$FAKE_REPO/target/release/peco-daemon"
: >"${FAKE_STATE:?}/cargo-ran"
exit 0
SHIM

  # 写 $BIN 失败一次后自动放行：回滚/恢复要能把旧二进制装回去，故旗标用完即焚。
  cat >"$SHIM_DIR/install" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
state="${FAKE_STATE:?}"
dest="${*: -1}"
bin="${PECO_DAEMON_BIN:-$HOME/.local/bin/peco-daemon}"
if [[ -e "$state/fail-binary-install" && "$dest" == "$bin" ]]; then
  rm -f "$state/fail-binary-install"
  # 真失败可能已经写了半截；留点垃圾才能验证「恢复」真的重写了 $BIN。
  printf 'half-written\n' >"$dest"
  printf 'install: simulated failure writing %s\n' "$dest" >&2
  exit 1
fi
exec /usr/bin/install "$@"
SHIM

  cat >"$SHIM_DIR/npm" <<'SHIM'
#!/usr/bin/env bash
set -uo pipefail
prefix="."
while [[ $# -gt 0 ]]; do
  case "$1" in
    --prefix) prefix="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$prefix/dist/assets"
printf '<div id="root"></div>\n' >"$prefix/dist/index.html"
printf 'console.log(1)\n' >"$prefix/dist/assets/app.js"
: >"${FAKE_STATE:?}/npm-ran"
exit 0
SHIM

  chmod +x "$SHIM_DIR"/*
}

sandbox_new() {
  cleanup_sandbox
  SANDBOX="$(mktemp -d /tmp/peco-deploy-test.XXXXXX)"
  FAKE_HOME="$SANDBOX/home"
  FAKE_REPO="$SANDBOX/repo"
  SHIM_DIR="$SANDBOX/bin"
  UNIT="$FAKE_HOME/.config/systemd/user/peco-daemon.service"
  mkdir -p "$FAKE_HOME/.config/systemd/user" "$SHIM_DIR" "$SANDBOX/systemd" \
    "$SANDBOX/cwd" "$FAKE_REPO/scripts" "$FAKE_REPO/crates/peco-daemon/src" \
    "$FAKE_REPO/peco-webui"
  cp "$SCRIPT_SRC" "$FAKE_REPO/scripts/deploy-daemon.sh"
  printf 'pub const HOME_DIR_NAME: &str = ".peco-daemon";\n' \
    >"$FAKE_REPO/crates/peco-daemon/src/config.rs"
  : >"$FAKE_REPO/crates/peco-daemon/Cargo.toml"
  echo inactive >"$SANDBOX/systemd/active"
  echo 0 >"$SANDBOX/systemd/mainpid"
  echo disabled >"$SANDBOX/systemd/enabled"
  : >"$SANDBOX/ss.txt"
  init_shims
}

# 干净环境跑脚本：只带 HOME / USER / PATH / shim 状态，别的一概没有 ——
# 「换一个干净 shell 再跑一次」正是被修复的那条路径。
#   run_script [VAR=value ...] -- <脚本参数...>
run_script() {
  local envs=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    envs+=("$1")
    shift
  done
  if [[ "${1:-}" == "--" ]]; then
    shift
  fi
  (
    cd "$SANDBOX/cwd" || exit 99
    env -i \
      HOME="$FAKE_HOME" \
      USER=peco-test \
      TERM=dumb \
      PATH="$SHIM_DIR:/usr/local/bin:/usr/bin:/bin" \
      FAKE_STATE="$SANDBOX/systemd" \
      FAKE_SS="$SANDBOX/ss.txt" \
      FAKE_UNIT="$UNIT" \
      FAKE_REPO="$FAKE_REPO" \
      "${envs[@]}" \
      bash "$FAKE_REPO/scripts/deploy-daemon.sh" "$@"
  )
}

dist_fixture() {
  local dir="$1"
  mkdir -p "$dir"
  printf '<div id="root"></div>\n' >"$dir/index.html"
}

# ── 用例 ──────────────────────────────────────────────────────────────────

# B1：--purge-data 的危险目标必须在 rm -rf 之前被拒，且不得真的删任何东西。
purge_data_refuses_dangerous_paths() {
  local home="$FAKE_HOME"
  mkdir -p "$home/.peco" "$home/.peco2" "$home/.peco-daemon"
  : >"$home/canary-home"
  : >"$home/.peco/server.db"
  : >"$home/.peco2/canary"
  : >"$home/.peco-daemon/peco.db"

  local -a targets=("$home" "$home/" "$home/.peco" "$home/.peco2" "/" ".." ".")
  local t out rc
  for t in "${targets[@]}"; do
    out="$(run_script PECO_DAEMON_CONFIRM_PURGE=1 PECO_DAEMON_HOME="$t" \
      -- uninstall --purge-data 2>&1)"
    rc=$?
    check_ne 0 "$rc" "purge '$t' 必须被拒绝"
    check_not_contains "data root removed" "$out" "purge '$t' 不得执行删除"
  done

  # 空串：数据根由 /api/peco 的 work_dir 反推得到空（work_dir 没有 <home> 前缀）。
  echo active >"$SANDBOX/systemd/active"
  echo 4242 >"$SANDBOX/systemd/mainpid"
  out="$(run_script PECO_DAEMON_CONFIRM_PURGE=1 \
    FAKE_WORK_DIR_OVERRIDE=/spaces/peco/work -- uninstall --purge-data 2>&1)"
  rc=$?
  check_ne 0 "$rc" "空数据根必须被拒绝"
  check_not_contains "data root removed" "$out" "空数据根不得执行删除"
  echo inactive >"$SANDBOX/systemd/active"

  check_file "$home/canary-home" "家目录标记必须还在"
  check_file "$home/.peco/server.db" "peco-server 的数据必须还在"
  check_file "$home/.peco2/canary" "被拉黑的数据根必须还在"
  check_file "$home/.peco-daemon/peco.db" "危险路径用例不该碰 daemon 数据根"
}

# B1：有活着的 peco-daemon 时不得 purge；进程消失后才放行。
purge_data_interlocks_with_a_live_daemon() {
  local root="$FAKE_HOME/.peco-daemon"
  mkdir -p "$root"
  : >"$root/peco.db"
  cp /bin/sleep "$SANDBOX/peco-daemon"
  "$SANDBOX/peco-daemon" 30 &
  local live=$!
  echo "$live" >"$root/daemon.pid"

  local out rc
  out="$(run_script PECO_DAEMON_CONFIRM_PURGE=1 -- uninstall --purge-data 2>&1)"
  rc=$?
  check_ne 0 "$rc" "有活着的 peco-daemon 时必须拒绝"
  check_contains "$live" "$out" "报错应指向那个 pid"
  check_file "$root/peco.db" "拒绝时数据必须还在"


  kill "$live" 2>/dev/null
  wait "$live" 2>/dev/null
  out="$(run_script PECO_DAEMON_CONFIRM_PURGE=1 -- uninstall --purge-data 2>&1)"
  rc=$?
  check_eq 0 "$rc" "pid 已消失时应放行：$out"
  check_contains "purging data root" "$out" "删之前应打印将要删的路径与体积"
  check_contains "peco.db" "$out" "删之前应打印目录内容摘要"
  check_no_file "$root/peco.db" "放行后数据应被删掉"
}

# B2：refresh-env 只换 PATH 那一行，数据根与静态层开关一字不改。
refresh_env_replaces_only_the_path_line() {
  local alt="$SANDBOX/alt-home" dist="$SANDBOX/dist"
  dist_fixture "$dist"
  local out rc

  out="$(run_script PECO_DAEMON_HOME="$alt" PECO_WEBUI_DIST="$dist" -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "install 应成功：$out"
  check_contains "Environment=\"PECO_HOME=$alt\"" "$(cat "$UNIT")" \
    "install 应把自定义数据根写进 unit"
  # 运维手工加的一行（脚本认识的开关里没有它）：refresh-env 只该换 PATH，
  # 全量重渲染会把它悄悄抹掉。
  sed -i 's|^StandardOutput=journal$|Environment="PECO_DAEMON_EXIT_POLICY=keep"\nStandardOutput=journal|' "$UNIT"
  check_contains "PECO_DAEMON_EXIT_POLICY=keep" "$(cat "$UNIT")" "手工加的行应在 unit 里"
  local before
  before="$(cat "$UNIT")"

  out="$(run_script PATH="$SHIM_DIR:/usr/bin:/bin:/opt/probe/bin" -- refresh-env 2>&1)"
  rc=$?
  check_eq 0 "$rc" "refresh-env 应成功：$out"
  local after
  after="$(cat "$UNIT")"
  check_contains "Environment=\"PECO_HOME=$alt\"" "$after" "refresh-env 不得重算数据根"
  check_contains "Environment=\"PECO_WEBUI_DIST=$dist\"" "$after" \
    "refresh-env 不得重算静态层"
  check_contains "/opt/probe/bin" "$after" "refresh-env 应刷新 PATH"
  check_eq "" "$(diff <(grep -v '^Environment="PATH=' <<<"$before") \
    <(grep -v '^Environment="PATH=' <<<"$after"))" \
    "除 PATH 行外 unit 必须一字不改"

  # 关掉静态层后再裸跑 refresh-env：那行不能自己长回来。
  out="$(run_script PECO_DAEMON_HOME="$alt" PECO_WEBUI_DIST= -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "关闭静态层的 install 应成功：$out"
  check_not_contains "PECO_WEBUI_DIST=" "$(cat "$UNIT")" "显式置空应不写 dist 行"
  out="$(run_script PATH="$SHIM_DIR:/usr/bin:/bin:/opt/probe2/bin" -- refresh-env 2>&1)"
  rc=$?
  check_eq 0 "$rc" "refresh-env 应成功：$out"
  check_not_contains "PECO_WEBUI_DIST=" "$(cat "$UNIT")" \
    "refresh-env 不得把静态层偷偷打开"
}

# B2：重跑 install 以已装 unit 为基线；换数据根必须显式承认。
install_keeps_the_installed_data_root() {
  local alt="$SANDBOX/alt-home" dist="$SANDBOX/dist" other="$SANDBOX/other-home"
  dist_fixture "$dist"
  local out rc

  out="$(run_script PECO_DAEMON_HOME="$alt" PECO_WEBUI_DIST="$dist" -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"

  local backups_before
  backups_before="$(find "$(dirname "$UNIT")" -name '*.bak.*' | wc -l)"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "干净 shell 重跑 install 应成功：$out"
  check_contains "Environment=\"PECO_HOME=$alt\"" "$(cat "$UNIT")" \
    "干净 shell 重跑 install 不得换数据根"
  check_eq "$backups_before" "$(find "$(dirname "$UNIT")" -name '*.bak.*' | wc -l)" \
    "内容没变的 install 不该再备份 unit（幂等）"
  check_contains "Environment=\"PECO_WEBUI_DIST=$dist\"" "$(cat "$UNIT")" \
    "干净 shell 重跑 install 不得关掉静态层"

  out="$(run_script PECO_DAEMON_HOME="$other" -- install 2>&1)"
  rc=$?
  check_ne 0 "$rc" "换数据根必须显式 --allow-home-change"
  check_contains "$alt" "$out" "拒绝信息应打印旧数据根"
  check_contains "$other" "$out" "拒绝信息应打印新数据根"
  check_contains "Environment=\"PECO_HOME=$alt\"" "$(cat "$UNIT")" \
    "被拒绝时 unit 不得改动"

  out="$(run_script PECO_DAEMON_HOME="$other" -- install --allow-home-change 2>&1)"
  rc=$?
  check_eq 0 "$rc" "--allow-home-change 应放行：$out"
  check_contains "Environment=\"PECO_HOME=$other\"" "$(cat "$UNIT")" \
    "放行后 unit 应记下新数据根"
}

# B3：全新 clone 上 dist 还不存在，install 要在构建之后才校验它。
fresh_clone_install_bootstraps_the_dist() {
  local out rc
  check_no_file "$FAKE_REPO/peco-webui/dist" "起点不应有 dist"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "空 dist 起步的 install 应成功：$out"
  check_file "$SANDBOX/systemd/cargo-ran" "应真的走到构建"
  check_file "$SANDBOX/systemd/npm-ran" "应真的构建前端"
  check_file "$FAKE_REPO/peco-webui/dist/index.html" "构建应产出 dist"
  check_contains "Environment=\"PECO_WEBUI_DIST=$FAKE_REPO/peco-webui/dist\"" \
    "$(cat "$UNIT")" "unit 应写入构建出来的 dist"

  rm -rf "$FAKE_REPO/peco-webui/dist"
  out="$(run_script -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "--no-build 缺 dist 必须拒绝"
  check_contains "webui dist not usable" "$out" "报错应指向 dist"
}

# B4：占用判定按端口，非 loopback 默认拒绝。
bind_addr_occupancy_and_public_guard() {
  local out rc
  dist_fixture "$FAKE_REPO/peco-webui/dist"

  write_ss "LISTEN 0 128 0.0.0.0:6971 0.0.0.0:* users:((\"peco-daemon\",pid=5150,fd=7))"
  out="$(run_script -- check 2>&1)"
  rc=$?
  check_ne 0 "$rc" "0.0.0.0:6971 被占时 check 必须失败"
  check_not_contains "is free" "$out" "不得报端口空闲"
  check_contains "5150" "$out" "应打印占用者的 pid"

  local line
  for line in \
    'LISTEN 0 128 [::]:6971 [::]:* users:(("x",pid=7001,fd=3))' \
    'LISTEN 0 128 *:6971 *:* users:(("y",pid=7002,fd=3))' \
    'LISTEN 0 128 myhost:6971 0.0.0.0:* users:(("z",pid=7003,fd=3))'; do
    write_ss "$line"
    out="$(run_script -- check 2>&1)"
    rc=$?
    check_ne 0 "$rc" "本地地址 '$line' 必须被判占用"
    check_not_contains "is free" "$out" "本地地址 '$line' 不得报空闲"
  done

  : >"$SANDBOX/ss.txt"
  out="$(run_script -- check 2>&1)"
  rc=$?
  check_eq 0 "$rc" "端口空闲时 check 应通过：$out"

  out="$(run_script PECO_DAEMON_BIND_ADDR=0.0.0.0:9999 -- check 2>&1)"
  rc=$?
  check_ne 0 "$rc" "非 loopback 默认必须拒绝"
  check_contains "only loopback" "$out" "报错应说明只支持 loopback"

  out="$(run_script PECO_DAEMON_BIND_ADDR=0.0.0.0:9999 PECO_DAEMON_ALLOW_PUBLIC=1 -- check 2>&1)"
  rc=$?
  check_eq 0 "$rc" "ALLOW_PUBLIC=1 应放行：$out"
  check_contains "WARN" "$out" "必须打 WARN"
  check_contains "NOT loopback" "$out" "WARN 必须说清风险"

  out="$(run_script "PECO_DAEMON_BIND_ADDR=[::1]:9999" -- check 2>&1)"
  rc=$?
  check_eq 0 "$rc" "[::1]:9999 应被接受：$out"
}

# B5：pid 不一致是失败条件，不是提示。
status_fails_on_pid_disagreement() {
  local alt="$SANDBOX/alt-home" dist="$SANDBOX/dist"
  mkdir -p "$alt"
  dist_fixture "$dist"
  local out rc

  run_script PECO_DAEMON_HOME="$alt" PECO_WEBUI_DIST="$dist" -- install >/dev/null 2>&1
  echo active >"$SANDBOX/systemd/active"
  echo 4242 >"$SANDBOX/systemd/mainpid"

  echo 9999 >"$alt/daemon.pid"
  out="$(run_script -- status 2>&1)"
  rc=$?
  check_eq 1 "$rc" "pid 不一致必须 exit 1：$out"
  check_contains "9999" "$out" "应打印 pid 文件里的值"
  check_contains "4242" "$out" "应打印 MainPID"
  check_contains "$alt/spaces/peco/work" "$out" "应打印原始 work_dir"

  echo 4242 >"$alt/daemon.pid"
  out="$(run_script -- status 2>&1)"
  rc=$?
  check_eq 0 "$rc" "pid 一致且 dist 存在应 exit 0：$out"

  rm -f "$alt/daemon.pid"
  out="$(run_script -- status 2>&1)"
  rc=$?
  check_eq 1 "$rc" "pid 文件缺失也算不一致"
}

# Nit 4 + Nit 5：unit 权限与 $UNIT.new 残留。
unit_mode_is_fixed_and_uninstall_cleans_leftovers() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local out rc
  out="$(
    umask 002
    run_script -- install 2>&1
  )"
  rc=$?
  check_eq 0 "$rc" "install 应成功：$out"
  check_eq 644 "$(stat -c %a "$UNIT")" "unit 权限应固定 0644（不随 umask）"

  : >"$UNIT.new"
  run_script -- uninstall >/dev/null 2>&1
  check_no_file "$UNIT.new" "uninstall 应清理 \$UNIT.new"
  check_no_file "$UNIT" "uninstall 应删掉 unit"
}

# Nit 9：端口准入在装二进制、构建之前。
install_admits_the_port_before_touching_the_binary() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  write_ss 'LISTEN 0 128 127.0.0.1:6971 0.0.0.0:* users:(("python3",pid=1,fd=3))'
  local out rc
  out="$(run_script -- install --takeover 2>&1)"
  rc=$?
  check_ne 0 "$rc" "身份不符必须拒绝接管"
  check_contains "refusing to take over pid 1" "$out" "报错应指向被拒的 pid"
  check_no_file "$FAKE_HOME/.local/bin/peco-daemon" "拒绝接管时不得覆盖二进制"
  check_no_file "$SANDBOX/systemd/cargo-ran" "准入应在构建之前"
}

# B6：换二进制前先备份；装完自证「跑的就是刚装进去的那个文件」，不成立就回滚。
binary_backup_and_rollback() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" out rc first_md5
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  check_eq "" "$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' 2>/dev/null)" \
    "首次 install 没有旧二进制，不该产生备份"
  first_md5="$(md5sum "$bin" | awk '{ print $1 }')"

  # 第二次 install：让 restart 之后的 $BIN 与 release 产物不一致 ——
  # 服务 active、探针也通，唯独跑的不是新代码，正是要拦的假绿灯。
  : >"$SANDBOX/systemd/corrupt-binary"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_ne 0 "$rc" "跑的不是新二进制时必须失败：$out"
  check_contains "已回滚" "$out" "报错必须写清已回滚"
  check_eq "$first_md5" "$(md5sum "$bin" | awk '{ print $1 }')" \
    "回滚后 BIN 必须等于上一份能跑的二进制"
  check_eq "active" "$(cat "$SANDBOX/systemd/active")" "回滚后服务应重新起来"
  check_eq "1" "$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' | wc -l)" \
    "第二次 install 应留下一份备份"
}

# B6：首次安装没有备份可回滚时，报错要说清这一点，不能假装回滚过。
first_install_without_backup_says_so() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" out rc
  : >"$SANDBOX/systemd/corrupt-binary"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_ne 0 "$rc" "跑的不是新二进制时必须失败：$out"
  check_contains "没有备份可回滚" "$out" "首次安装应明说没有回滚点"
  check_not_contains "已回滚" "$out" "没有备份时不得声称已回滚"
  check_eq "" "$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' 2>/dev/null)" \
    "首次安装不该凭空造出备份"
}

# B6：备份只留最新 N 份；0 份（等于不留回滚点）在停服之前就被拒。
backup_retention_keeps_latest_n() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" dir out rc i legacy
  dir="$(dirname "$bin")"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"

  # 真机上遗留的点号命名备份：只认 bak-<ts> 时它既不参与淘汰也不被 --purge-bin 删，
  # 永远躺在盘上。
  legacy="$dir/peco-daemon.bak.20261118-221147"
  cp /bin/true "$legacy"
  touch -d '2 days ago' "$legacy"

  for i in 1 2 3 4; do
    out="$(run_script PECO_DAEMON_KEEP_BACKUPS=2 -- install --no-build 2>&1)"
    rc=$?
    check_eq 0 "$rc" "第 $i 次重装应成功：$out"
  done
  check_eq "2" "$(find "$dir" -name 'peco-daemon.bak*' | wc -l)" \
    "只应保留最新 2 份备份（点号命名的旧备份占同一个名额）"
  check_no_file "$legacy" "点号命名的旧备份必须参与淘汰"

  out="$(run_script PECO_DAEMON_KEEP_BACKUPS=0 -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "0 份备份必须被拒绝：$out"
  check_contains "PECO_DAEMON_KEEP_BACKUPS" "$out" "报错应指向那个变量"
  check_eq "active" "$(cat "$SANDBOX/systemd/active")" \
    "拒绝要发生在停服之前（服务不能被留在停着的状态）"
}

# B6：新二进制起来了但探针不通（最可能的失败形态）也必须回滚 —— 否则服务停在
# 停止态、旧二进制躺在备份里没人收拾。
unhealthy_new_binary_rolls_back() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" out rc first_md5 backup
  local src="$FAKE_REPO/target/release/peco-daemon"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  first_md5="$(md5sum "$bin" | awk '{ print $1 }')"

  # 换一份不同的 release 产物：回滚后 $BIN 的 md5 才能证明换回了旧的那一份。
  cp /bin/cat "$src"
  chmod +x "$src"
  : >"$SANDBOX/systemd/unhealthy-next-start"
  out="$(run_script -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "新二进制不健康时必须失败：$out"
  check_contains "新二进制没起来" "$out" "报错必须写清根因"
  check_contains "已回滚到" "$out" "报错必须写清已回滚"
  backup="$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' | sort | tail -n 1)"
  check_contains "$backup" "$out" "报错必须给出回滚用的备份路径"
  check_eq "$first_md5" "$(md5sum "$bin" | awk '{ print $1 }')" \
    "回滚后 BIN 必须等于上一份能跑的二进制"
  check_eq "active" "$(cat "$SANDBOX/systemd/active")" "回滚后服务应重新起来"
  check_eq "1" "$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' | wc -l)" \
    "应留下一份备份"
}

# B6：install 在停服之后失败，$BIN 可能已被半写 —— 必须用本次备份装回旧二进制
# 并重启，别把人留在停机现场。
failed_install_restores_previous_binary() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" out rc first_md5 backup
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  first_md5="$(md5sum "$bin" | awk '{ print $1 }')"

  : >"$SANDBOX/systemd/fail-binary-install"
  out="$(run_script -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "安装失败时必须失败：$out"
  check_contains "安装失败" "$out" "报错必须写清安装失败"
  check_contains "已恢复旧二进制并重启" "$out" "报错必须写清已恢复并重启"
  backup="$(find "$(dirname "$bin")" -name 'peco-daemon.bak-*' | sort | tail -n 1)"
  check_contains "$backup" "$out" "报错必须给出用于恢复的备份路径"
  check_eq "$first_md5" "$(md5sum "$bin" | awk '{ print $1 }')" \
    "BIN 必须被恢复成旧二进制（不是半写的残骸）"
  check_eq "active" "$(cat "$SANDBOX/systemd/active")" "恢复后服务必须重新起来"
}

# R1：新旧与保留只认 mtime。真机上历史备份名（bak-deploy-<ts>）按字母序恒排最后，
# 于是刚建的备份被当成最旧淘汰、回滚装回隔夜二进制 —— 这条用例钉的就是它。
backup_order_ignores_legacy_names() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" dir out rc first_md5 legacy remaining
  dir="$(dirname "$bin")"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  first_md5="$(md5sum "$bin" | awk '{ print $1 }')"

  # 名字带 deploy- 前缀、mtime 却更旧（当年 cp -p 把源文件的 mtime 一起备份了）。
  legacy="$dir/peco-daemon.bak-deploy-20261125-164542"
  cp /bin/true "$legacy"
  touch -d '2 days ago' "$legacy"

  # 换一份内容不同的产物 + 让自证失败 → 必须回滚到「本次刚建的备份」。
  cp /bin/cat "$FAKE_REPO/target/release/peco-daemon"
  chmod +x "$FAKE_REPO/target/release/peco-daemon"
  : >"$SANDBOX/systemd/corrupt-binary"
  out="$(run_script PECO_DAEMON_KEEP_BACKUPS=1 -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "自证失败时必须失败：$out"
  check_contains "已回滚" "$out" "必须写清已回滚"
  check_eq "$first_md5" "$(md5sum "$bin" | awk '{ print $1 }')" \
    "回滚必须装回本次刚建的备份，而不是名字排序最后的 bak-deploy"
  check_no_file "$legacy" "更旧的历史备份应先被淘汰"
  remaining="$(find "$dir" -name 'peco-daemon.bak-*' -printf '%f\n')"
  check_matches '^peco-daemon\.bak-[0-9]{14}(-[0-9]+)?$' "$remaining" \
    "保留的必须是本次新建的备份（$remaining）"
}

# R3：md5 相同、服务也 active、探针也通，但进程跑的是被替换掉的旧 inode。
# 旧实现比路径字符串（剥掉 " (deleted)" 后两侧都等于 $BIN）会放过这个假绿灯。
verify_rejects_a_replaced_inode() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" out rc first_md5
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  first_md5="$(md5sum "$bin" | awk '{ print $1 }')"

  : >"$SANDBOX/systemd/stale-exe"
  out="$(run_script -- install --no-build 2>&1)"
  rc=$?
  check_ne 0 "$rc" "进程跑的是旧 inode 时必须判红：$out"
  check_contains "已回滚" "$out" "必须写清已回滚"
  check_contains "inode" "$out" "报错应指出 inode 不一致"
  check_eq "$first_md5" "$(md5sum "$bin" | awk '{ print $1 }')" \
    "回滚后 BIN 必须是上一份能跑的二进制"
  check_eq "active" "$(cat "$SANDBOX/systemd/active")" "回滚后服务应重新起来"
}

# R5：--purge-bin 只删主文件等于把几百 MB 备份留在盘上；删之前必须先打印清单与体积。
uninstall_purge_bin_removes_backups() {
  dist_fixture "$FAKE_REPO/peco-webui/dist"
  local bin="$FAKE_HOME/.local/bin/peco-daemon" dir out rc legacy legacy_dot neighbor
  dir="$(dirname "$bin")"
  out="$(run_script -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "首次 install 应成功：$out"
  out="$(run_script -- install --no-build 2>&1)"
  rc=$?
  check_eq 0 "$rc" "第二次 install 应成功：$out"
  check_eq "1" "$(find "$dir" -name 'peco-daemon.bak-*' | wc -l)" "第二次 install 应留下 1 份备份"

  legacy="$dir/peco-daemon.bak-deploy-20261125-164542"
  cp /bin/true "$legacy"
  legacy_dot="$dir/peco-daemon.bak.20261118-221147"
  cp /bin/true "$legacy_dot"
  neighbor="$dir/peco-daemon.bak.not-a-backup"
  : >"$neighbor"

  out="$(run_script -- uninstall --purge-bin 2>&1)"
  rc=$?
  check_eq 0 "$rc" "uninstall --purge-bin 应成功：$out"
  check_no_file "$bin" "主二进制应被删掉"
  check_no_file "$legacy" "历史命名的备份也应被删掉"
  check_contains "$legacy" "$out" "删之前应打印备份清单（含具体路径）"
  check_no_file "$legacy_dot" "点号命名的备份也应被删掉"
  check_contains "$legacy_dot" "$out" "清单里应包含点号命名的备份"
  check_contains "binary backup(s)" "$out" "应打印备份份数"
  check_contains "total:" "$out" "应打印总体积"
  check_file "$neighbor" "命名不匹配 pattern 的文件不该被顺手删掉"
}

write_ss() {
  {
    printf 'State Recv-Q Send-Q Local Address:Port Peer Address:Port Process\n'
    printf '%s\n' "$1"
  } >"$SANDBOX/ss.txt"
}

# ── 运行 ──────────────────────────────────────────────────────────────────

# B7：代理环境与 PATH 同源：install 照抄、refresh-env 刷新、缺值时保留基线。
#
# 这条用例钉的是真故障：本机出网要走登录 shell 里的本地代理，systemd --user 的
# 环境是干净的，unit 少了这几行，daemon 的模型请求只会得到
# 「error sending request for url (.../v1/messages)」——既没有状态码也没有原因。
proxy_env_is_propagated_and_refreshable() {
  local dist="$SANDBOX/dist"
  dist_fixture "$dist"
  local out rc unit_text

  out="$(run_script PECO_WEBUI_DIST="$dist" \
    HTTPS_PROXY=http://127.0.0.1:7890 NO_PROXY="localhost,127.0.0.1" -- install 2>&1)"
  rc=$?
  check_eq 0 "$rc" "带代理变量的 install 应成功：$out"
  unit_text="$(cat "$UNIT")"
  check_contains 'Environment="HTTPS_PROXY=http://127.0.0.1:7890"' "$unit_text" \
    "install 应把 HTTPS_PROXY 写进 unit"
  check_contains 'Environment="NO_PROXY=localhost,127.0.0.1"' "$unit_text" \
    "install 应把 NO_PROXY 写进 unit"

  # 只改一个变量：它必须被刷新，而没给的 NO_PROXY 必须保留基线（不是被抹掉）。
  out="$(run_script HTTPS_PROXY=http://127.0.0.1:7891 -- refresh-env 2>&1)"
  rc=$?
  check_eq 0 "$rc" "refresh-env 应成功：$out"
  unit_text="$(cat "$UNIT")"
  check_contains 'Environment="HTTPS_PROXY=http://127.0.0.1:7891"' "$unit_text" \
    "refresh-env 应换掉 HTTPS_PROXY 的值"
  check_not_contains "7890" "$unit_text" "旧代理值不得残留"
  check_contains 'Environment="NO_PROXY=localhost,127.0.0.1"' "$unit_text" \
    "调用者没给 NO_PROXY 时应沿用已装 unit 的基线"
  check_eq "1" "$(grep -c '^Environment="HTTPS_PROXY=' <<<"$unit_text")" \
    "HTTPS_PROXY 只能有一行（重复行会在 systemd 里叠成两份环境）"

  # 裸跑 refresh-env（干净环境、没有任何代理变量）：基线仍在，不该被清空。
  out="$(run_script PATH="$SHIM_DIR:/usr/bin:/bin:/opt/probe/bin" -- refresh-env 2>&1)"
  rc=$?
  check_eq 0 "$rc" "裸跑 refresh-env 应成功：$out"
  unit_text="$(cat "$UNIT")"
  check_contains 'Environment="HTTPS_PROXY=http://127.0.0.1:7891"' "$unit_text" \
    "没有代理变量时不得抹掉已装好的代理"
  check_contains "/opt/probe/bin" "$unit_text" "PATH 仍应被刷新"
}

ALL_TESTS=(
  purge_data_refuses_dangerous_paths
  purge_data_interlocks_with_a_live_daemon
  refresh_env_replaces_only_the_path_line
  proxy_env_is_propagated_and_refreshable
  install_keeps_the_installed_data_root
  fresh_clone_install_bootstraps_the_dist
  bind_addr_occupancy_and_public_guard
  status_fails_on_pid_disagreement
  unit_mode_is_fixed_and_uninstall_cleans_leftovers
  install_admits_the_port_before_touching_the_binary
  binary_backup_and_rollback
  first_install_without_backup_says_so
  backup_retention_keeps_latest_n
  unhealthy_new_binary_rolls_back
  failed_install_restores_previous_binary
  backup_order_ignores_legacy_names
  verify_rejects_a_replaced_inode
  uninstall_purge_bin_removes_backups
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
