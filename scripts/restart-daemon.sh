#!/usr/bin/env bash
# ============================================================================
# peco-daemon 安全重启（编译 → 停服 → 换二进制 → 自证跑的是新二进制）
# ============================================================================
# 只做编排：路径解析、boot 消息、分离、加锁、编译、md5/inode 判据与事后自证；
# 装二进制 / 写 unit / 健康探测 / 备份回滚全部交给 scripts/deploy-daemon.sh。
#
# 顺序是硬的：编译永远排在停服之前。编译失败时旧服务仍在跑，机器不会被留在
# 「服务已停、新二进制也没编出来」的半死状态。
#
# 用法:
#   bash scripts/restart-daemon.sh [--todo TEXT | --todo-file PATH]
#                                  [--target peco|ws_<id>|<conversation-id>]
#                                  [--no-build] [--no-restart] [--dry-run]
#                                  [--foreground] [--detach]
#                                  [--service NAME] [--port N]
#                                  [--takeover] [--allow-home-change]
#                                  [--allow-foreign-service]
#                                  [--ready-timeout N] [--deploy-timeout N]
#                                  [--build-timeout N] [--keep-backups N]
#
#   --todo / --todo-file  重启后要跑的第一条用户消息，装成 $PECO_HOME/boot/<target>.md
#   --target              收件人：peco（默认）| ws_<id> | 会话 id（文件名由脚本拼，别带 .md）
#   --no-build            不编译，直接用 target/release/peco-daemon
#   --no-restart          只编译 + 装 boot 消息，不动任何进程
#   --dry-run             只打印计划：不编译、不写 boot 文件、不建锁、不写日志
#   --foreground          强制前台同步（即使调用者就位于目标服务的 cgroup 内）
#   --detach              强制异步分离（默认只在调用者位于目标服务 cgroup 内时才分离）
#   --service             服务名（默认 peco-daemon）；unit 必须已安装且 ExecStart 是 peco-daemon
#   --allow-foreign-service  放行非 peco-daemon 的服务名 / 保护端口 / 尚未安装的 unit
#   --port                覆盖探针端口（默认取 daemon.toml 的 bind_addr）
#   --takeover            透传给 deploy install：允许接管占着端口的旧进程
#   --allow-home-change   透传给 deploy install：允许数据根变化
#   --ready-timeout       事后自证的等待窗口（秒，默认 30）
#   --deploy-timeout      整段 deploy 调用的预算（秒，默认 180，最小 1）：超时按失败收尾
#   --build-timeout       编译超时（秒，默认 1800）
#   --keep-backups        换二进制时保留几份备份（透传给 deploy-daemon.sh）
#
# 默认前台同步执行，故退出码就是本次重启的结果：
#   0 成功 | 1 失败（旧服仍在跑 / 已回滚到备份）| 2 失败且没有可用的 daemon
# 只有调用者位于目标服务的 cgroup 内（停服会连带杀掉自己）或显式 --detach 时才分离；
# 分离时 0 只表示「已排队」，结果看日志尾行。
#
# 日志: $PECO_HOME/logs/restart.log（落盘前剥掉 ANSI 颜色码，deploy 的输出带色），
# 结尾恒为可 grep 的一行，带 pid 以免并发 worker 的结论互相冒充：
#   === restart OK <iso> (pid N) ===   或   === restart FAILED <reason> (pid N) ===
#
# 环境变量（与 deploy-daemon.sh 同名，未给则各自解析）：
#   PECO_HOME / PECO_DAEMON_HOME   数据根（缺省 $HOME/<config.rs 的 HOME_DIR_NAME>）
#   PECO_DAEMON_BIN                二进制（缺省取已装 unit 的 ExecStart）
#   PECO_DAEMON_SERVICE            服务名（默认 peco-daemon）
#   PECO_DAEMON_UNIT_DIR           unit 目录（默认 ${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user）
#   PECO_DAEMON_BIND_ADDR          监听地址（默认取 daemon.toml 的 bind_addr）
#   PECO_DAEMON_KEEP_BACKUPS       备份份数（默认 3，由 deploy-daemon.sh 使用）
#   PECO_DAEMON_SELF_CGROUP        调用者 cgroup 文件（默认 /proc/self/cgroup，仅测试用）
# ============================================================================

set -euo pipefail

SELF="$(readlink -f "${BASH_SOURCE[0]}")"
ORIG_ARGS=("$@")
REPO_DIR="$(cd "$(dirname "$SELF")/.." && pwd)"
DEPLOY="$REPO_DIR/scripts/deploy-daemon.sh"
CONFIG_SRC="$REPO_DIR/crates/peco-daemon/src/config.rs"

# 日志不加颜色码：这个文件是被 grep 的运维数据（尤其结尾那行结论标记）。
LOG_TO_FILE=0
RESTART_LOG=""
MARKER_WRITTEN=0
LOCK_OWNED=0

log() {
  local line
  line="$(printf '[restart] %s' "$*")"
  printf '%s\n' "$line"
  if [[ "$LOG_TO_FILE" == "1" ]]; then
    printf '%s\n' "$line" >>"$RESTART_LOG"
  fi
}
log_warn() { log "[WARN] $*"; }
die()      { printf '[restart][ERROR] %s\n' "$*" >&2; exit 1; }

usage() {
  awk 'NR < 2 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$SELF"
}

# ── 小工具 ────────────────────────────────────────────────────────────────
md5_of() { md5sum -- "$1" 2>/dev/null | awk '{ print $1 }'; }

# 「跑的是不是这个文件」只认 inode：/proc/<pid>/exe 是符号链接，路径字符串比不出
# 身份 —— 旧 inode 被替换后尾巴带 " (deleted)"，剥掉后缀就把「旧二进制」洗成了
# 「当前文件」；符号链接还会让两侧形态不同。设备号 + inode 号才是同一个文件。
# 与 deploy-daemon.sh 的同名函数重复，理由同 probe_host_of。
inode_of() { stat -Lc '%d:%i' -- "$1" 2>/dev/null || true; }

strip_ansi() { LC_ALL=C sed -E $'s/\x1b\\[[0-9;]*[A-Za-z]//g'; }

require_uint() {
  local name="$1" value="$2"
  [[ "$value" =~ ^[0-9]+$ ]] || die "$name must be a non-negative integer: $value"
}

# deploy-daemon.sh 的规则是「至少留 1 份」（0 份等于没有回滚点），这里提前拦：
# 否则 dry-run 说一切就绪，真跑时在停服之后才被 deploy 拒掉。
require_positive() {
  local name="$1" value="$2"
  [[ "$value" =~ ^[1-9][0-9]*$ ]] || die "$name must be a positive integer: $value"
}

# 探针：本机自签证书必须跳过校验；探测一律绕过代理（HTTPS_PROXY 在登录 shell 里
# 很常见，让探针走代理就等于探测一个不是这台机器的端点）。
probe_curl() {
  local -a args=(-fsS --max-time 2 --noproxy '*')
  if [[ "$PROBE_INSECURE" == "1" ]]; then args+=(-k); fi
  curl "${args[@]}" "$PROBE_URL"
}

# 通配地址换成回环：0.0.0.0 / [::] 上的实例本机一定连得到。
# 这段与 deploy-daemon.sh 的 probe_host_of 重复，是有意的：deploy-daemon.sh 有顶层
# 命令、不能被 source，为共享这十几行去改造它不划算。
probe_host_of() {
  local addr="$1" host port
  case "$addr" in
    \[*\]:*) host="${addr%:*}" ; port="${addr##*:}" ;;
    *:*)     host="${addr%:*}" ; port="${addr##*:}" ;;
    *)       host="$addr"      ; port=""           ;;
  esac
  case "$host" in
    0.0.0.0|"") host="127.0.0.1" ;;
    "[::]"|"::") host="[::1]" ;;
  esac
  if [[ -n "$port" ]]; then
    printf '%s:%s' "$host" "$port"
  else
    printf '%s' "$host"
  fi
}

# daemon.toml 的 [daemon] 段里某个键的值（去掉引号）。
toml_daemon_value() {
  local home="$1" key="$2" file="$1/daemon.toml"
  [[ -f "$file" ]] || return 0
  awk -v k="$key" '
    /^[[:space:]]*\[/ {
      in_daemon = ($0 ~ /^[[:space:]]*\[daemon\]([[:space:]]*(#|$))/)
      next
    }
    in_daemon {
      line = $0
      sub(/^[[:space:]]*/, "", line)
      if (line ~ ("^" k "[[:space:]]*=")) {
        sub(/^[^=]*=[[:space:]]*/, "", line)
        gsub(/^"|"[[:space:]]*$/, "", line)
        print line
        exit
      }
    }
  ' "$file"
}

# unit 的 ExecStart 第一个 token。`%h` 只在会被展开的字段里有意义（ExecStart 就是），
# 而 systemd --user 的 %h 就是 $HOME。
unit_exec_start_of() {
  local unit="$1" raw marker=$'\x01'
  raw="$(sed -nE 's/^ExecStart=(.*)$/\1/p' "$unit" 2>/dev/null | tail -n 1)"
  [[ -n "$raw" ]] || return 0
  raw="${raw//%%/$marker}"
  raw="${raw//%h/$HOME}"
  raw="${raw//$marker/%}"
  printf '%s' "${raw%%[[:space:]]*}"
}

# boot 文件名即收件人：先挡住路径分隔符与前导点，别让 --target 变成任意写入。
boot_name_of() {
  local target="$1"
  case "$target" in
    ""|.*|*/*) return 1 ;;
  esac
  printf '%s.md' "$target"
}

# ── 参数 ──────────────────────────────────────────────────────────────────
TODO_TEXT=""
TODO_GIVEN=0
TODO_FILE=""
TODO_FILE_GIVEN=0
TARGET="peco"
NO_BUILD=0
NO_RESTART=0
DRY_RUN=0
FOREGROUND=0
DETACH=0
DETACHED=0
TAKEOVER=0
ALLOW_HOME_CHANGE=0
ALLOW_FOREIGN=0
SERVICE_OPT=""
PORT_OPT=""
READY_TIMEOUT=30
DEPLOY_TIMEOUT=180
BUILD_TIMEOUT=1800
KEEP_BACKUPS=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --todo)          TODO_TEXT="${2?--todo needs a value}"; TODO_GIVEN=1; shift 2 ;;
    --todo-file)     TODO_FILE="${2?--todo-file needs a path}"; TODO_FILE_GIVEN=1; shift 2 ;;
    --target)        TARGET="${2:?--target needs a value}"; shift 2 ;;
    --no-build)      NO_BUILD=1; shift ;;
    --no-restart)    NO_RESTART=1; shift ;;
    --dry-run)       DRY_RUN=1; shift ;;
    --foreground)    FOREGROUND=1; shift ;;
    --detach)        DETACH=1; shift ;;
    --detached)      DETACHED=1; shift ;;
    --takeover)      TAKEOVER=1; shift ;;
    --allow-home-change) ALLOW_HOME_CHANGE=1; shift ;;
    --allow-foreign-service) ALLOW_FOREIGN=1; shift ;;
    --service)       SERVICE_OPT="${2:?--service needs a value}"; shift 2 ;;
    --port)          PORT_OPT="${2:?--port needs a value}"; shift 2 ;;
    --ready-timeout) READY_TIMEOUT="${2:?--ready-timeout needs a value}"; shift 2 ;;
    --deploy-timeout) DEPLOY_TIMEOUT="${2:?--deploy-timeout needs a value}"; shift 2 ;;
    --build-timeout) BUILD_TIMEOUT="${2:?--build-timeout needs a value}"; shift 2 ;;
    --keep-backups)  KEEP_BACKUPS="${2:?--keep-backups needs a value}"; shift 2 ;;
    -h|--help)       usage; exit 0 ;;
    *)               die "unknown option: $1 (try --help)" ;;
  esac
done

[[ -n "$TODO_TEXT" && -n "$TODO_FILE" ]] && die "--todo and --todo-file are mutually exclusive"
# 空串不等于「没给」：--todo "" 会静默写成空消息，daemon 那边只会告警并永久保留。
if [[ "$TODO_GIVEN" == "1" ]]; then
  [[ -n "${TODO_TEXT//[[:space:]]/}" ]] || die "--todo must not be empty"
fi
if [[ "$TODO_FILE_GIVEN" == "1" ]]; then
  [[ -n "$TODO_FILE" ]] || die "--todo-file must not be empty"
fi
require_uint "--ready-timeout" "$READY_TIMEOUT"
# timeout(1) 把 0 读作「不限时」，而 --ready-timeout 0 是「立刻放弃」：同一个 0 在两个
# 超时上含义相反。这里拒绝 0，否则「给了预算」会被静默解释成「干脆不设预算」。
[[ "$DEPLOY_TIMEOUT" =~ ^[1-9][0-9]*$ ]] \
  || die "--deploy-timeout must be an integer >= 1: $DEPLOY_TIMEOUT (timeout(1) reads 0 as *no limit*, so 0 would drop the budget instead of expiring it; --ready-timeout 0 means the opposite)"
require_uint "--build-timeout" "$BUILD_TIMEOUT"
if [[ -n "$KEEP_BACKUPS" ]]; then require_positive "--keep-backups" "$KEEP_BACKUPS"; fi
if [[ -n "$PORT_OPT" ]]; then
  require_uint "--port" "$PORT_OPT"
  (( PORT_OPT >= 1 && PORT_OPT <= 65535 )) || die "--port out of range: $PORT_OPT"
fi
# 文件名由脚本拼（<target>.md），带了后缀就成了 peco.md.md。
case "$TARGET" in
  *.md) die "--target takes a bare name, not a file name: $TARGET (drop the .md)" ;;
esac
if [[ -n "$TODO_FILE" ]]; then
  [[ -f "$TODO_FILE" ]] || die "todo file not found: $TODO_FILE"
  # 分离后的 worker 从别的 cwd 起来，相对路径会指向别处。
  TODO_FILE="$(readlink -f "$TODO_FILE")"
fi

[[ -n "${HOME:-}" ]] || die "HOME is unset"
[[ -f "$DEPLOY" ]] || die "deploy script not found: $DEPLOY"

# 既有服务占着的端口：这个脚本只该重启自己的 daemon，探针指过去只会误导。
PROTECTED_PORTS=(9227 6969 6970 9233)
if [[ -n "$PORT_OPT" && "$ALLOW_FOREIGN" != "1" ]]; then
  for p in "${PROTECTED_PORTS[@]}"; do
    if [[ "$PORT_OPT" == "$p" ]]; then
      die "--port $p belongs to an existing service (9227/6969/6970/9233); refusing. Use --allow-foreign-service only if you own it."
    fi
  done
fi

# ── 路径解析 ──────────────────────────────────────────────────────────────
SERVICE="${SERVICE_OPT:-${PECO_DAEMON_SERVICE:-peco-daemon}}"
UNIT_DIR="${PECO_DAEMON_UNIT_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user}"
UNIT="$UNIT_DIR/$SERVICE.service"

# 数据根：显式 PECO_HOME 优先；PECO_DAEMON_HOME 是 deploy-daemon.sh 的同义变量 ——
# 两个脚本必须认出同一个根，否则 boot 消息会写进没人读的目录。
DATA_HOME_FROM_PECO_HOME=0
if [[ -n "${PECO_HOME:-}" ]]; then
  DATA_HOME="$PECO_HOME"
  PECO_HOME_SOURCE="PECO_HOME"
  DATA_HOME_FROM_PECO_HOME=1
elif [[ -n "${PECO_DAEMON_HOME:-}" ]]; then
  DATA_HOME="$PECO_DAEMON_HOME"
  PECO_HOME_SOURCE="PECO_DAEMON_HOME"
else
  HOME_DIR_NAME="$(bash "$DEPLOY" _parse-home "$CONFIG_SRC")" \
    || die "cannot parse HOME_DIR_NAME from $CONFIG_SRC"
  DATA_HOME="$HOME/$HOME_DIR_NAME"
  PECO_HOME_SOURCE="HOME_DIR_NAME=$HOME_DIR_NAME"
fi

if [[ -n "${PECO_DAEMON_BIN:-}" ]]; then
  BIN="$PECO_DAEMON_BIN"
  BIN_SOURCE="PECO_DAEMON_BIN"
elif [[ -f "$UNIT" ]]; then
  BIN="$(unit_exec_start_of "$UNIT")"
  BIN_SOURCE="unit ExecStart ($UNIT)"
  if [[ -z "$BIN" ]]; then
    BIN="$HOME/.local/bin/peco-daemon"
    BIN_SOURCE="default (unit has no ExecStart)"
  fi
else
  BIN="$HOME/.local/bin/peco-daemon"
  BIN_SOURCE="default (unit not installed: $UNIT)"
fi
[[ "$BIN" == /* ]] || die "binary path must be absolute: $BIN"

# ── 服务身份护栏 ──────────────────────────────────────────────────────────
# --service 只该指向自己的 daemon：换二进制会把 $BIN 和 unit 一起改掉，指错名字
# 等于替别人的服务做决定。名字对上也不够 —— unit 存在时必须看 ExecStart 指向谁。
if [[ "$ALLOW_FOREIGN" == "1" ]]; then
  if [[ "$SERVICE" != "peco-daemon" ]]; then
    log_warn "foreign service accepted (--allow-foreign-service): $SERVICE"
  fi
else
  if [[ ! -f "$UNIT" ]]; then
    die "service unit not installed: $UNIT (there is nothing to restart), refused before touching anything. Use --allow-foreign-service if you mean to install it."
  fi
  exec_start="$(unit_exec_start_of "$UNIT")"
  if [[ "$(basename "${exec_start:-missing}")" != "peco-daemon" ]]; then
    die "refusing to operate on '$SERVICE': $UNIT starts '${exec_start:-<no ExecStart>}', which is not peco-daemon. Use --allow-foreign-service if this is intended."
  fi
fi

# 与 crates/peco-daemon/src/config.rs 的 DEFAULT_BIND_ADDR 同步，只在
# daemon.toml 没写 bind_addr 时兜底。
BIND_ADDR="${PECO_DAEMON_BIND_ADDR:-$(toml_daemon_value "$DATA_HOME" bind_addr)}"
BIND_ADDR="${BIND_ADDR:-127.0.0.1:6971}"
PROBE_HOST="$(probe_host_of "$BIND_ADDR")"
if [[ -n "$PORT_OPT" ]]; then
  PROBE_HOST="${PROBE_HOST%:*}:$PORT_OPT"
fi
# 证书与私钥成对配齐才开 HTTPS，缺一侧 daemon 仍走明文 —— 探针必须跟它一致，
# 否则「健康检查失败」会变成一场协议猜谜。
if [[ -n "$(toml_daemon_value "$DATA_HOME" tls_cert)" ]] \
  && [[ -n "$(toml_daemon_value "$DATA_HOME" tls_key)" ]]; then
  PROBE_SCHEME="https"
  PROBE_INSECURE=1
else
  PROBE_SCHEME="http"
  PROBE_INSECURE=0
fi
PROBE_URL="$PROBE_SCHEME://$PROBE_HOST/api/auth/status"

LOG_DIR="$DATA_HOME/logs"
RESTART_LOG="$LOG_DIR/restart.log"
LOCK_DIR="$LOG_DIR/restart.lock.d"
RELEASE_BIN="$REPO_DIR/target/release/peco-daemon"

BOOT_FILE=""
if [[ -n "$TODO_TEXT" || -n "$TODO_FILE" ]]; then
  BOOT_NAME="$(boot_name_of "$TARGET")" || die "--target must be a plain name without '/' or leading dot: $TARGET"
  BOOT_FILE="$DATA_HOME/boot/$BOOT_NAME"
fi

# boot 消息的收件人必须在库里存在。daemon 对 ws_ 前缀的文件名不做存在性检查就当成
# 空间 id（boot.rs resolve_target），要到投递时才归类 Skipped —— 那时服务已经重启完，
# 操作者看到的是一次成功的重启，消息却永远留在目录里等下一次启动。
BOOT_DB="$DATA_HOME/peco.db"
boot_target_verdict() {
  python3 - "$BOOT_DB" "$TARGET" <<'PYQ'
import sqlite3, sys
db, target = sys.argv[1], sys.argv[2]
try:
    c = sqlite3.connect("file:%s?mode=ro" % db, uri=True)
    if target.startswith("ws_"):
        row = c.execute("SELECT deleted_at, work_dir FROM workspaces WHERE id=?", (target,)).fetchone()
        if row is None:
            # 抄错一个字符就会走到这里。按前 12 字符找同前缀的行，把真 id 交回去。
            near = [r[0] for r in c.execute(
                "SELECT id FROM workspaces WHERE id LIKE ?", (target[:12] + "%",))]
            print("missing\t" + (near[0] if len(near) == 1 else ""))
        elif row[0] is not None:
            print("trashed\t")
        else:
            print("ok\t\t" + (row[1] or ""))
    else:
        hit = c.execute("SELECT 1 FROM conversations WHERE id=?", (target,)).fetchone()
        print("ok\t" if hit else "missing\t")
except Exception as exc:
    print("error\t%s" % exc)
PYQ
}
check_boot_target() {
  [[ -n "$BOOT_FILE" ]] || return 0
  # 保留空间由 bootstrap 打开，恒可投；此时库里可能还没有行。
  [[ "$TARGET" == "peco" ]] && return 0
  if [[ ! -r "$BOOT_DB" ]] || ! command -v python3 >/dev/null 2>&1; then
    log_warn "boot target not verified: no readable $BOOT_DB (or no python3)"
    return 0
  fi
  local verdict status suggest work_dir
  verdict="$(boot_target_verdict)" || { log_warn "boot target not verified: query failed"; return 0; }
  status="${verdict%%$'\t'*}"
  suggest="$(printf '%s' "$verdict" | cut -f2)"
  work_dir="$(printf '%s' "$verdict" | cut -f4)"
  case "$status" in
    ok)
      [[ -z "$work_dir" || -d "$work_dir" ]] \
        || die "--target $TARGET has no work_dir on disk ($work_dir); the daemon would skip it as WorkDirMissing"
      ;;
    missing)
      if [[ -n "$suggest" ]]; then
        die "--target $TARGET is not a space in $BOOT_DB; did you mean $suggest (copy it verbatim, do not retype)"
      fi
      die "--target $TARGET is not a space in $BOOT_DB; the daemon would keep this message forever"
      ;;
    trashed) die "--target $TARGET is in the recycle bin; the daemon would keep this message forever" ;;
    *) log_warn "boot target not verified: $verdict" ;;
  esac
}

check_boot_target

# ── 分离策略 ──────────────────────────────────────────────────────────────
# 要 stop/restart 的正是调用者可能所在的那个 cgroup：unit 没写 KillMode，缺省是
# control-group，stop 会连 cgroup 里所有进程一起 SIGTERM。脚本若留在里面，会在
# 「刚停完服、还没装二进制」的窗口里被自己触发的 stop 杀掉，留下半死服务。
SELF_CGROUP_FILE="${PECO_DAEMON_SELF_CGROUP:-/proc/self/cgroup}"

caller_in_service_cgroup() {
  [[ -r "$SELF_CGROUP_FILE" ]] || return 1
  grep -qF -- "$SERVICE.service" "$SELF_CGROUP_FILE" 2>/dev/null
}

# 默认前台同步：只有前台才能把 1/2 退出码交回调用方。仅两种情况分离：
# 调用者自己就在目标 cgroup 里（不分离必死），或显式 --detach。
should_detach() {
  if [[ "$NO_RESTART" == "1" ]]; then return 1; fi
  if [[ "$DETACHED" == "1" ]]; then return 1; fi
  if [[ "$FOREGROUND" == "1" ]]; then return 1; fi
  if [[ "$DETACH" == "1" ]]; then return 0; fi
  caller_in_service_cgroup
}

# ── dry-run ───────────────────────────────────────────────────────────────
# 零副作用：不编译、不建目录、不写 boot 文件、不建锁、不碰日志。只读地算一遍
# 计划——包括「md5 相同就走 restart，不同才走 install」这个关键分叉。
if [[ "$DRY_RUN" == "1" ]]; then
  printf '[restart] dry-run: nothing will be built, written or restarted\n'
  printf '  repo:        %s\n' "$REPO_DIR"
  printf '  data root:   %s   (from %s)\n' "$DATA_HOME" "$PECO_HOME_SOURCE"
  printf '  service:     %s\n' "$SERVICE"
  if [[ -f "$UNIT" ]]; then
    printf '  unit:        %s\n' "$UNIT"
  else
    printf '  unit:        %s   (missing)\n' "$UNIT"
  fi
  printf '  binary:      %s   (from %s)\n' "$BIN" "$BIN_SOURCE"
  release_md5="$(md5_of "$RELEASE_BIN" || true)"
  installed_md5="$(md5_of "$BIN" || true)"
  printf '  release bin: %s   (md5 %s)\n' "$RELEASE_BIN" "${release_md5:-<missing>}"
  printf '  installed:   md5 %s\n' "${installed_md5:-<missing>}"
  if [[ "$NO_BUILD" == "1" ]]; then
    printf '  build:       skipped (--no-build)\n'
  else
    printf '  build:       cargo build --release -p peco-daemon (timeout %ss)\n' "$BUILD_TIMEOUT"
  fi
  printf '  deploy:      bash scripts/deploy-daemon.sh (timeout %ss)\n' "$DEPLOY_TIMEOUT"
  if [[ "$NO_RESTART" == "1" ]]; then
    printf '  plan:        build only (--no-restart: nothing is installed or restarted)\n'
  elif [[ -n "$release_md5" && "$release_md5" == "$installed_md5" ]]; then
    printf '  plan:        md5 identical -> deploy-daemon.sh restart (no copy, keeps ETXTBSY out)\n'
  else
    printf '  plan:        md5 differs -> deploy-daemon.sh install --no-build (backup + rollback + health)\n'
  fi
  if should_detach; then
    printf '  execution:   detached (exit code only says "queued"; the result is in the log tail)\n'
  else
    printf '  execution:   foreground (synchronous: the exit code is the result)\n'
  fi
  printf '  probe:       %s\n' "$PROBE_URL"
  printf '  boot:        %s\n' "${BOOT_FILE:-<none>}"
  printf '  log:         %s\n' "$RESTART_LOG"
  printf '  lock:        %s\n' "$LOCK_DIR"
  exit 0
fi

DETACH_ENV_KEYS=(
  HOME USER LOGNAME PATH
  PECO_HOME PECO_DAEMON_HOME PECO_DAEMON_SERVICE PECO_DAEMON_BIN
  PECO_DAEMON_UNIT_DIR PECO_DAEMON_BIND_ADDR PECO_DAEMON_KEEP_BACKUPS
  PECO_DAEMON_LOG_DIR PECO_WEBUI_DIST PECO_LOG
  HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY
  http_proxy https_proxy all_proxy no_proxy
  XDG_CONFIG_HOME XDG_RUNTIME_DIR CARGO_HOME RUSTUP_HOME
)

detach_worker() {
  local unit="peco-daemon-restart-$(date +%s)" key
  if command -v systemd-run >/dev/null 2>&1; then
    local -a passthrough=()
    # transient unit 拿不到调用者的环境（只有 manager 自己那份：HOME + 系统 PATH），
    # 少传 PATH 会让 cargo 找不到 ~/.cargo/bin，少传代理会让依赖下载失败。
    for key in "${DETACH_ENV_KEYS[@]}"; do
      if [[ -n "${!key+x}" ]]; then passthrough+=("--setenv=$key=${!key}"); fi
    done
    if systemd-run --user --collect --unit="$unit" --working-directory="$REPO_DIR" \
      "${passthrough[@]}" -- bash "$SELF" --detached "${ORIG_ARGS[@]}" >/dev/null 2>&1; then
      # 排队成功不等于跑起来了：systemd-run 只负责把 unit 交给 manager。
      sleep 1
      if [[ "$(systemctl --user is-active "$unit" 2>/dev/null || true)" != "failed" ]]; then
        printf '[restart] queued as transient unit %s\n' "$unit"
        printf '[restart] exit 0 means queued, not done. result: tail -f %s   (journal: journalctl --user -u %s)\n' \
          "$RESTART_LOG" "$unit"
        return 0
      fi
      printf '[restart][WARN] transient unit %s failed to start\n' "$unit" >&2
      systemctl --user reset-failed "$unit" 2>/dev/null || true
    else
      printf '[restart][WARN] systemd-run unavailable or refused to queue the worker\n' >&2
    fi
  fi

  # setsid 不换 cgroup（session 不等于 cgroup）：调用者若就在目标服务的 cgroup 里，
  # 这次 stop 会连 worker 一起 SIGTERM，必然半死在「已停服、还没装二进制」的窗口。
  if caller_in_service_cgroup; then
    printf '[restart][ERROR] refusing to detach: this shell is inside the %s cgroup and systemd-run cannot move the worker out of it (setsid does not leave a cgroup).\n' "$SERVICE" >&2
    printf '  Stopping the service now would kill this restart mid-way. Do it by hand from a shell outside that cgroup:\n' >&2
    printf '    1) cargo build --release -p peco-daemon        # 或 bash %s --no-restart\n' "$SELF" >&2
    printf '    2) bash %s install --no-build                  # deploy 负责备份/回滚/健康检查\n' "$DEPLOY" >&2
    printf '    3) bash %s status\n' "$DEPLOY" >&2
    return 1
  fi
  # 兜底路径不把 stdout 接进日志：worker 自己写日志，接过来就每行两份。
  setsid nohup "$SELF" --detached "${ORIG_ARGS[@]}" >/dev/null 2>&1 </dev/null &
  printf '[restart] queued as pid %s (exit 0 means queued, not done); result: tail -f %s\n' "$!" "$RESTART_LOG"
  return 0
}

if should_detach; then
  detach_worker || exit 1
  exit 0
fi

# ── worker：收尾保证与结论标记 ────────────────────────────────────────────
# 失败路径上删掉本次写的 boot 消息：没有发生重启，这条消息已失去上下文，留着会在
# 下一次无关的启动里被投递给目标会话。--no-restart 是「排队等下次启动」，故保留。
drop_boot_message() {
  [[ "$NO_RESTART" == "1" ]] && return 0
  [[ -n "$BOOT_FILE" && -f "$BOOT_FILE" ]] || return 0
  rm -f -- "$BOOT_FILE"
  log "boot message dropped: $BOOT_FILE (no restart happened; it stays queued only after a successful or --no-restart run)"
}

cleanup() {
  local rc=$?
  if [[ "$LOCK_OWNED" == "1" ]]; then rm -rf "$LOCK_DIR" || true; fi
  # set -e 的意外退出（某个命令非零而我们没显式 finish）也必须留下可 grep 的结论。
  if [[ "$MARKER_WRITTEN" != "1" ]]; then
    MARKER_WRITTEN=1
    drop_boot_message || true
    log "=== restart FAILED unexpected exit $rc (pid $$) ===" || true
  fi
}
trap cleanup EXIT

finish() {
  local rc="$1" reason="${2:-unknown}"
  MARKER_WRITTEN=1
  if [[ "$rc" == "0" ]]; then
    log "=== restart OK $(date -Is) (pid $$) ==="
  else
    drop_boot_message
    log "=== restart FAILED $reason (pid $$) ==="
  fi
  exit "$rc"
}

# mkdir 是原子的，且锁与 fd 无关 —— 不用 flock：锁随打开的文件描述被子进程继承，
# 新建的 daemon 会一直握着它，第二次重启就被自己上一轮留下的锁挡死。
# 持有者消失就清锁：崩溃留下的空锁不该永久封死重启。
acquire_lock() {
  local holder
  if mkdir "$LOCK_DIR" 2>/dev/null; then
    LOCK_OWNED=1
  else
    holder="$(cat "$LOCK_DIR/pid" 2>/dev/null || true)"
    if [[ -z "$holder" ]]; then
      # 另一个 worker 可能刚 mkdir、pid 还没落盘：等一下再确认，别把活锁当死锁清掉。
      sleep 1
      holder="$(cat "$LOCK_DIR/pid" 2>/dev/null || true)"
    fi
    if [[ -n "$holder" && "$holder" != "$$" ]] && kill -0 "$holder" 2>/dev/null; then
      finish 1 "another restart is already running (lock holder pid $holder, $LOCK_DIR)"
    fi
    log "clearing stale restart lock (holder pid ${holder:-unknown} is gone)"
    rm -rf "$LOCK_DIR"
    if ! mkdir "$LOCK_DIR" 2>/dev/null; then
      finish 1 "cannot acquire restart lock: $LOCK_DIR"
    fi
    LOCK_OWNED=1
  fi
  printf '%s' "$$" >"$LOCK_DIR/pid"
}

# 契约的 1/2 分界看可观测状态，不采信上游退出码：还有健康的 daemon 在答探针
# = 旧服（或回滚后的备份）仍在跑 → 1；连一个能答话的 daemon 都没有 → 2（人工）。
failure_exit_code() {
  local state
  state="$(systemctl --user is-active "$SERVICE" 2>/dev/null || true)"
  if [[ "$state" == "active" ]] && probe_curl >/dev/null 2>&1; then
    printf '1'
  else
    printf '2'
  fi
}

# --takeover / --allow-home-change 只有 deploy 的 install 认；restart 子命令一个参数都不收
# （收到就报 unknown option 并失败）。故这两个开关只拼进 install 那一次调用 —— md5 相同
# 走 restart 是默认分叉，无条件透传会让它必然失败。
DEPLOY_EXTRA_ARGS=()
if [[ "$TAKEOVER" == "1" ]]; then DEPLOY_EXTRA_ARGS+=(--takeover); fi
if [[ "$ALLOW_HOME_CHANGE" == "1" ]]; then DEPLOY_EXTRA_ARGS+=(--allow-home-change); fi

# 整段 deploy 连编译带停服带健康检查一起限时：卡死时交给状态判定收尾，而不是无限等。
run_deploy() {
  local rc=0
  if (
    export PECO_DAEMON_SERVICE="$SERVICE"
    export PECO_DAEMON_BIN="$BIN"
    export PECO_DAEMON_UNIT_DIR="$UNIT_DIR"
    if [[ -n "$KEEP_BACKUPS" ]]; then
      export PECO_DAEMON_KEEP_BACKUPS="$KEEP_BACKUPS"
    fi
    # 只把「数据根来自 PECO_HOME」这一种情况显式传给 deploy：默认路径下不传，
    # unit 里就不会因为我们的调用凭空多出一行 Environment="PECO_HOME=..."。
    if [[ "$DATA_HOME_FROM_PECO_HOME" == "1" ]]; then
      export PECO_DAEMON_HOME="$DATA_HOME"
    fi
    cd "$REPO_DIR"
    timeout "$DEPLOY_TIMEOUT" bash "$DEPLOY" "$@"
  ) 2>&1 | strip_ansi | tee -a "$RESTART_LOG"; then
    rc=0
  else
    rc="${PIPESTATUS[0]}"
  fi
  if [[ "$rc" == "124" || "$rc" == "137" ]]; then
    log_warn "deploy exceeded --deploy-timeout ${DEPLOY_TIMEOUT}s and was killed"
  fi
  return "$rc"
}

build_binary() {
  if [[ "$NO_BUILD" == "1" ]]; then
    [[ -f "$RELEASE_BIN" ]] || finish 1 "--no-build requires $RELEASE_BIN"
    log "skipping build (--no-build)"
    return 0
  fi
  command -v cargo >/dev/null 2>&1 \
    || finish 1 "cargo not found in PATH (use --no-build to skip building)"
  log "building: cargo build --release -p peco-daemon (timeout ${BUILD_TIMEOUT}s), output -> $RESTART_LOG"
  local started="$SECONDS"
  if ! ( cd "$REPO_DIR" && timeout "$BUILD_TIMEOUT" cargo build --release -p peco-daemon 2>&1 | strip_ansi | tee -a "$RESTART_LOG" ); then
    # 编译失败时旧服一个字节都没动过：这是「先编后停」买到的东西。
    finish 1 "build failed after $((SECONDS - started))s (old service untouched)"
  fi
  log "build ok in $((SECONDS - started))s"
}

# 上游刚验过一遍，这里再验一遍：每段只对自己的输入负责，而「服务 active + 探针通」
# 在两种情况下是假阳性 —— 内核还映射着被替换掉的旧 inode（exe 尾巴带 " (deleted)"），
# 或装进去的根本不是刚编出来的那个文件。故判据是 md5 + inode，不是路径字符串。
verify_daemon() {
  local expected_md5="$1" deadline=$((SECONDS + READY_TIMEOUT))
  local state pid exe_inode bin_inode started_pid="" stable=0 installed_md5
  VERIFY_REASON=""

  installed_md5="$(md5_of "$BIN" || true)"
  if [[ "$installed_md5" != "$expected_md5" ]]; then
    VERIFY_REASON="$BIN has md5 ${installed_md5:-<unreadable>}, expected $expected_md5"
    return 1
  fi
  bin_inode="$(inode_of "$BIN")"
  if [[ -z "$bin_inode" ]]; then
    VERIFY_REASON="cannot stat $BIN"
    return 1
  fi

  while [[ "$SECONDS" -lt "$deadline" ]]; do
    state="$(systemctl --user is-active "$SERVICE" 2>/dev/null || true)"
    pid="$(systemctl --user show -p MainPID --value "$SERVICE" 2>/dev/null || true)"
    if [[ "$state" == "active" && -n "$pid" && "$pid" != "0" ]]; then
      exe_inode="$(inode_of "/proc/$pid/exe")"
      if [[ -z "$exe_inode" || "$exe_inode" != "$bin_inode" ]]; then
        VERIFY_REASON="MainPID $pid runs inode ${exe_inode:-<unreadable>} ($(readlink "/proc/$pid/exe" 2>/dev/null || echo '<unreadable>')), but $BIN is inode $bin_inode"
        return 1
      fi
      if probe_curl >/dev/null 2>&1; then
        if [[ -n "$started_pid" && "$pid" != "$started_pid" ]]; then
          VERIFY_REASON="MainPID changed during the stability window ($started_pid -> $pid)"
          return 1
        fi
        started_pid="$pid"
        stable=$((stable + 1))
        if [[ "$stable" -ge 3 ]]; then
          log "verified: MainPID $pid runs $BIN (inode $bin_inode, md5 $expected_md5), probe ok for ${stable}s"
          return 0
        fi
      else
        stable=0
      fi
    fi
    sleep 1
  done
  VERIFY_REASON="no 3s stable probe within ${READY_TIMEOUT}s (last state=${state:-unknown}, pid=${pid:-?})"
  return 1
}

main() {
  mkdir -p "$LOG_DIR"
  LOG_TO_FILE=1
  acquire_lock

  log "=== restart begin $(date -Is) (pid $$) ==="
  log "repo=$REPO_DIR service=$SERVICE data=$DATA_HOME probe=$PROBE_URL"
  log "binary=$BIN (from $BIN_SOURCE)"
  if [[ "$DETACHED" == "1" ]]; then log "worker pid $$"; fi

  if [[ -n "$BOOT_FILE" ]]; then
    mkdir -p "$DATA_HOME/boot"
    if [[ -e "$BOOT_FILE" ]]; then
      log_warn "overwriting queued boot message: $BOOT_FILE"
    fi
    if [[ -n "$TODO_FILE" ]]; then
      cp -- "$TODO_FILE" "$BOOT_FILE"
    else
      printf '%s\n' "$TODO_TEXT" >"$BOOT_FILE"
    fi
    log "boot message queued: $BOOT_FILE ($(stat -c %s "$BOOT_FILE") bytes, target=$TARGET)"
  fi

  build_binary
  EXPECTED_MD5="$(md5_of "$RELEASE_BIN")" || finish 1 "cannot hash $RELEASE_BIN"
  [[ -n "$EXPECTED_MD5" ]] || finish 1 "cannot hash $RELEASE_BIN"
  log "release md5 $EXPECTED_MD5 ($RELEASE_BIN)"

  if [[ "$NO_RESTART" == "1" ]]; then
    BIN_MD5="$(md5_of "$BIN" || true)"
    if [[ "$BIN_MD5" == "$EXPECTED_MD5" ]]; then
      log "--no-restart: $BIN already matches the release binary"
    else
      log "--no-restart: $BIN (md5 ${BIN_MD5:-missing}) still differs; run without --no-restart to install it"
    fi
    if [[ -n "$BOOT_FILE" ]]; then
      log "--no-restart: boot message stays queued for the next start"
    fi
    finish 0
  fi

  BIN_MD5="$(md5_of "$BIN" || true)"
  if [[ "$BIN_MD5" == "$EXPECTED_MD5" ]]; then
    # md5 相同就不复制：覆盖运行中的可执行文件会 ETXTBSY，而内容没变，只要重启。
    log "installed binary already matches (md5 $EXPECTED_MD5): deploy-daemon.sh restart"
    if ! run_deploy restart; then
      finish "$(failure_exit_code)" "deploy-daemon.sh restart failed"
    fi
  else
    # 备份 / 回滚 / 健康检查都在 deploy 那一侧，这里只决定「该不该换文件」。
    log "installed binary differs (md5 ${BIN_MD5:-missing}): deploy-daemon.sh install --no-build"
    if ! run_deploy install --no-build "${DEPLOY_EXTRA_ARGS[@]}"; then
      finish "$(failure_exit_code)" "deploy-daemon.sh install --no-build failed"
    fi
  fi

  if ! verify_daemon "$EXPECTED_MD5"; then
    finish "$(failure_exit_code)" "self-check failed: $VERIFY_REASON"
  fi

  # 装过 boot 消息就交代它的去向：daemon 启动后会把投递成功的那条删掉，
  # 剩下的就是「这轮没送到」——它不会被丢掉，下次启动还会再试。
  if [[ -n "$BOOT_FILE" ]]; then
    if [[ -f "$BOOT_FILE" ]]; then
      log "waiting up to 30s for the daemon to consume $BOOT_FILE"
      local deadline=$((SECONDS + 30))
      while [[ "$SECONDS" -lt "$deadline" && -f "$BOOT_FILE" ]]; do sleep 1; done
    fi
    if [[ -f "$BOOT_FILE" ]]; then
      # 「还排队」本身不说明原因；daemon 在投递处留了带原因的日志，抓回来给操作者。
      if command -v journalctl >/dev/null 2>&1; then
        local why
        why="$(journalctl --user -u "$SERVICE.service" --no-pager --since "-3 min" 2>/dev/null \
          | grep -F "peco_daemon::boot" | tail -3)"
        [[ -n "$why" ]] && log "boot log says: $why"
      fi
      log "boot message still queued (the daemon keeps it for the next start)"
    else
      log "boot message delivered (consumed by the daemon)"
    fi
  fi

  finish 0
}

main
