//! boot 目录启动序列：重启前写下的消息，在 daemon 起来后自己投递成某个会话的一条
//! 用户消息并跑一轮。
//!
//! 这一步与 HTTP 服务并行：它投的每一条都会起一整轮 agent（分钟级），串在启动链上
//! 等于把首屏挡在门后。也正因为它是「启动附带的事」，任何 IO / 解析 / 投递失败都只
//! 告警 —— 一条消息投不出去不该让 daemon 起不来。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tracing::{info, warn};

use crate::db::conversations;
use crate::state::AppState;
use crate::wake::deliver::{Delivery, DeliverySink, WakeDelivery, WakeTarget};

/// 启动目录名，相对 `$PECO_HOME`。
const BOOT_DIR_NAME: &str = "boot";

/// 启动前钩子脚本的文件名。
const PRE_START_SCRIPT: &str = "user_start.sh";

/// 启动消息的文件后缀。
const BOOT_FILE_EXT: &str = "md";

/// 文件名等于它时投给 Peco 空间。
const PECO_STEM: &str = "peco";

/// 文件名以它开头时投给同名空间的空间会话。
const WS_PREFIX: &str = "ws_";

/// 置位则整段跳过启动序列。
const DISABLE_ENV: &str = "PECO_START_DISABLE";

/// 钩子脚本超时秒数；`0` 表示不限时。
const SCRIPT_TIMEOUT_ENV: &str = "PECO_START_SCRIPT_TIMEOUT_SECS";

/// 钩子脚本的默认超时。
const DEFAULT_SCRIPT_TIMEOUT_SECS: u64 = 300;

/// 一条启动消息的字符上限。
const MAX_MESSAGE_CHARS: usize = 32_768;

/// 一条启动消息的字节上限：UTF-8 单字符最多 4 字节，读更多也留不下来。
const MAX_MESSAGE_BYTES: u64 = (MAX_MESSAGE_CHARS as u64) * 4;

/// `$PECO_HOME/boot` 与它派生出的固定路径。
struct BootPaths {
    root: PathBuf,
    /// 数据根：钩子脚本的 cwd，也是日志目录的父目录。
    home: PathBuf,
}

impl BootPaths {
    fn new(home: &Path) -> Self {
        Self {
            root: home.join(BOOT_DIR_NAME),
            home: home.to_path_buf(),
        }
    }

    fn pre_start_script(&self) -> PathBuf {
        self.root.join(PRE_START_SCRIPT)
    }

    /// 钩子脚本的 stdout/stderr 追加到这里。
    ///
    /// 不并进 daemon 的日志流：钩子是用户脚本，可能一次吐几十行，混进 `PECO_LOG`
    /// 之后「daemon 说了什么」与「脚本说了什么」就再也分不开。
    fn script_log(&self) -> PathBuf {
        self.home.join("logs").join("user_start.log")
    }
}

/// 一次启动序列的开关。
///
/// 环境变量只在 [`BootOptions::from_env`] 读一次，序列本体只吃解析结果：读进程级
/// 状态的代码彼此串行才可靠，而序列本体要能被多个用例并发跑。
struct BootOptions {
    disabled: bool,
    /// 钩子脚本超时；`None` = 不限时。
    script_timeout: Option<Duration>,
}

impl BootOptions {
    fn from_env() -> Self {
        Self {
            disabled: env_flag(DISABLE_ENV),
            script_timeout: script_timeout(),
        }
    }
}

/// 一次启动序列的计数，只为收尾那条 info 服务。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BootReport {
    delivered: usize,
    kept: usize,
}

/// 后台跑一次启动序列。
///
/// 调用方 `tokio::spawn` 它而不 `await`：一条启动消息会起一整轮 agent（分钟级），
/// 等它跑完才开 HTTP 等于把首屏挡在门外；它要的库、目标空间与投递端在装配完成时
/// 都已就位，先起后起不影响投递结果。
pub async fn run_start_sequence(state: AppState, delivery: Arc<WakeDelivery>) {
    let dir = BootPaths::new(&state.config.peco_home);
    let options = BootOptions::from_env();

    let report = run(
        &dir,
        &options,
        &state.pool,
        &state.env.peco.ws_id,
        delivery.as_ref(),
    )
    .await;
    info!(
        delivered = report.delivered,
        kept = report.kept,
        "boot sequence finished"
    );
}

/// 启动序列本体：钩子脚本 → 逐个启动文件投递。
///
/// 投递端与库都以参数给出，测试因此能塞假投递端、不建真空间；环境变量同理，
/// 由 [`BootOptions`] 带进来。
async fn run(
    dir: &BootPaths,
    options: &BootOptions,
    pool: &SqlitePool,
    peco_ws_id: &str,
    sink: &dyn DeliverySink,
) -> BootReport {
    if options.disabled {
        info!("boot sequence skipped (PECO_START_DISABLE is set)");
        return BootReport::default();
    }

    let log = dir.script_log();
    match run_pre_start_script(dir, options.script_timeout).await {
        ScriptOutcome::Missing => info!("no pre-start script; skipped"),
        ScriptOutcome::NotRegularFile => warn!(
            file = %dir.pre_start_script().display(),
            "pre-start script is not a regular file and symlinks are not followed; skipped"
        ),
        ScriptOutcome::Exited(Some(0)) => info!(log = %log.display(), "pre-start script finished"),
        ScriptOutcome::Exited(code) => warn!(
            code = ?code,
            log = %log.display(),
            "pre-start script exited non-zero; continuing"
        ),
        ScriptOutcome::TimedOut(after) => warn!(
            ?after,
            log = %log.display(),
            "pre-start script timed out and was killed; continuing"
        ),
        ScriptOutcome::Failed(error) => warn!(
            error = %error,
            log = %log.display(),
            "pre-start script failed; continuing"
        ),
    }

    let mut report = BootReport::default();
    for path in boot_files(&dir.root).await {
        if deliver_file(&path, pool, peco_ws_id, sink).await {
            report.delivered += 1;
        } else {
            report.kept += 1;
        }
    }
    report
}

/// 扫 `boot/` 下的 `*.md` 普通文件，按文件名排序。
///
/// 排序是为了让同一批消息的先后可预期：目录枚举顺序取决于文件系统，不排序时
/// 两次启动给出两种顺序。
///
/// 不跟随符号链接（`file_type()` 回的是链接自身）：数据根之外的文件不该被当成
/// 待投递消息读进会话、再被删掉。
async fn boot_files(root: &Path) -> Vec<PathBuf> {
    let mut entries = match tokio::fs::read_dir(root).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            info!(dir = %root.display(), "no boot dir; nothing to deliver");
            return Vec::new();
        }
        Err(e) => {
            warn!(dir = %root.display(), error = %e, "cannot read the boot dir");
            return Vec::new();
        }
    };

    let mut files = Vec::new();
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let path = entry.path();
                match entry.file_type().await {
                    Ok(kind) if kind.is_file() => {}
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(file = %path.display(), error = %e, "cannot stat the boot entry");
                        continue;
                    }
                }
                if path.extension().and_then(|ext| ext.to_str()) != Some(BOOT_FILE_EXT) {
                    continue;
                }
                files.push(path);
            }
            Ok(None) => break,
            Err(e) => {
                warn!(dir = %root.display(), error = %e, "cannot read a boot dir entry");
                break;
            }
        }
    }
    files.sort();
    files
}

/// 投递一个启动文件；返回 `true` 表示已投递并删掉。
///
/// 只有 `Delivered` 才删：那一声结论是「消息已经进了会话」的唯一证据。其余四种
/// （让路、空间没了、真失败）都还留着下次启动重试的余地 —— 删掉就是丢消息，而多投
/// 一轮的代价远小于丢一条用户的话。
async fn deliver_file(
    path: &Path,
    pool: &SqlitePool,
    peco_ws_id: &str,
    sink: &dyn DeliverySink,
) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        warn!(file = %path.display(), "boot file has no usable name; kept");
        return false;
    };

    let target = match resolve_target(pool, peco_ws_id, stem).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            warn!(
                stem,
                file = %path.display(),
                "boot target unresolved (expects peco, ws_<id> or a conversation id); kept"
            );
            return false;
        }
        Err(e) => {
            warn!(stem, file = %path.display(), error = %e, "cannot resolve the boot target; kept");
            return false;
        }
    };

    let Some(text) = read_message(path).await else {
        return false;
    };

    match sink.deliver(&target, text).await {
        Delivery::Delivered => {
            info!(
                ws_id = %target.ws_id,
                conversation_id = ?target.conversation_id,
                file = %path.display(),
                "boot message delivered"
            );
            if let Err(e) = tokio::fs::remove_file(path).await {
                warn!(
                    file = %path.display(),
                    error = %e,
                    "cannot remove the delivered boot file; it will be delivered again"
                );
            }
            true
        }
        Delivery::Busy | Delivery::Deferred => {
            warn!(
                ws_id = %target.ws_id,
                file = %path.display(),
                "boot target is busy or not open; kept for the next start"
            );
            false
        }
        Delivery::Skipped => {
            warn!(
                ws_id = %target.ws_id,
                file = %path.display(),
                "boot target space is gone; kept"
            );
            false
        }
        Delivery::Failed(error) => {
            warn!(
                ws_id = %target.ws_id,
                file = %path.display(),
                error = %error,
                "boot message delivery failed; kept"
            );
            false
        }
    }
}

/// 文件名 → 投递目标；`Ok(None)` 表示目标不存在（文件留着）。
///
/// `peco` 与 `ws_*` 是空间级落点：投递端会找到或建出该空间的 `@master` 空间会话。
/// 其余一律当作会话 id，且必须已存在于 `conversations` —— 为猜出来的 id 建会话
/// 只会在用户的对话列表里凭空多出一条空壳。
async fn resolve_target(
    pool: &SqlitePool,
    peco_ws_id: &str,
    stem: &str,
) -> Result<Option<WakeTarget>, sqlx::Error> {
    if stem == PECO_STEM {
        return Ok(Some(WakeTarget::space(peco_ws_id)));
    }
    if stem.starts_with(WS_PREFIX) {
        return Ok(Some(WakeTarget::space(stem)));
    }
    match conversations::find_by_id(pool, stem).await? {
        Some(row) => Ok(Some(WakeTarget::conversation(row.workspace_id, row.id))),
        None => Ok(None),
    }
}

/// 读一条启动消息；`None` 表示这条不值得投（空正文或读不动）。
async fn read_message(path: &Path) -> Option<String> {
    let raw = match read_message_text(path).await {
        Ok(raw) => raw,
        Err(e) => {
            warn!(file = %path.display(), error = %e, "cannot read the boot file; kept");
            return None;
        }
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        warn!(file = %path.display(), "boot message is empty; kept");
        return None;
    }

    // 上限按字符数算而不是字节数：按字节切会把多字节字符劈成坏字符串，投进会话的
    // 就不是「短一点的消息」，而是无法解析的正文。
    if trimmed.chars().count() > MAX_MESSAGE_CHARS {
        warn!(
            file = %path.display(),
            limit = MAX_MESSAGE_CHARS,
            "boot message truncated at the character limit"
        );
        return Some(truncate_chars(trimmed, MAX_MESSAGE_CHARS).to_string());
    }
    Some(trimmed.to_string())
}

/// 读启动文件的正文，最多读 [`MAX_MESSAGE_BYTES`] 字节。
///
/// 先看长度再读：boot 目录里的文件是用户手写的，一个放错的 GB 级文件不该在启动路径上
/// 先吃满内存。读得下整份时仍要求合法 UTF-8；只有被字节上限切开的结尾用 lossy 兜住
/// —— 那几个字节注定被字符上限截掉，为它放弃整条消息不值当。
async fn read_message_text(path: &Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    if len <= MAX_MESSAGE_BYTES {
        let mut raw = String::new();
        file.read_to_string(&mut raw).await?;
        return Ok(raw);
    }

    let mut buf = Vec::with_capacity(MAX_MESSAGE_BYTES as usize);
    file.take(MAX_MESSAGE_BYTES).read_to_end(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 按字符数截断，保留完整 UTF-8 边界。
fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// 钩子脚本的执行结果。
#[derive(Debug, PartialEq, Eq)]
enum ScriptOutcome {
    /// 没有配置钩子。
    Missing,
    /// 已退出；被信号终止时 `code` 为 `None`。
    Exited(Option<i32>),
    /// 超时后被终止。
    TimedOut(Duration),
    /// 路径存在但不是普通文件（符号链接、目录等），跳过执行。
    NotRegularFile,
    /// 起不来或等不到，文案即原因。
    Failed(String),
}

/// 跑 `boot/user_start.sh`：cwd = `$PECO_HOME`，输出追加到 `logs/user_start.log`。
///
/// 脚本执行完不删：它是配置，不是一次性消息，每次启动都要跑。
async fn run_pre_start_script(dir: &BootPaths, timeout: Option<Duration>) -> ScriptOutcome {
    let path = dir.pre_start_script();
    // 与 boot 文件同一口径：不跟随符号链接。链到别的脚本上的钩子不该被执行；
    // 钩子是配置，跳过也把它留着。
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return ScriptOutcome::NotRegularFile,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ScriptOutcome::Missing,
        Err(e) => return ScriptOutcome::Failed(e.to_string()),
    }

    let log_path = dir.script_log();
    if let Some(parent) = log_path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        return ScriptOutcome::Failed(format!("cannot create '{}': {e}", parent.display()));
    }
    let mut log = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(log) => log,
        Err(e) => {
            return ScriptOutcome::Failed(format!("cannot open '{}': {e}", log_path.display()));
        }
    };
    {
        use std::io::Write as _;
        // 追加型日志没有天然边界：不写分隔行，就分不清哪几行属于这次启动。
        let _ = writeln!(
            log,
            "\n===== boot sequence @ {} =====",
            chrono::Local::now().to_rfc3339()
        );
        let _ = log.flush();
    }
    let stderr_log = match log.try_clone() {
        Ok(log) => log,
        Err(e) => return ScriptOutcome::Failed(e.to_string()),
    };

    let mut command = script_command(&path);
    command
        .current_dir(&dir.home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(stderr_log));

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return ScriptOutcome::Failed(format!("cannot spawn '{}': {e}", path.display()));
        }
    };

    let waited = match timeout {
        None => child.wait().await,
        Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
            Ok(waited) => waited,
            Err(_) => {
                // 只杀直接子进程：钩子有没有起后台进程我们无从判断，在启动路径上
                // 做进程组记账不值当。
                let _ = child.kill().await;
                return ScriptOutcome::TimedOut(limit);
            }
        },
    };
    match waited {
        Ok(status) => ScriptOutcome::Exited(status.code()),
        Err(e) => ScriptOutcome::Failed(e.to_string()),
    }
}

/// 有可执行位就直接 exec，没有就交给 `sh`。
///
/// 写完忘记 `chmod +x` 是最常见的形态，静默不执行会让「我明明写了钩子」无从解释。
fn script_command(path: &Path) -> Command {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let executable = std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if executable {
            return Command::new(path);
        }
    }
    let mut command = Command::new("sh");
    command.arg(path);
    command
}

/// 布尔型环境开关：`1` / `true` / `yes` / `on`（大小写不敏感）为真。
fn env_flag(key: &str) -> bool {
    match std::env::var(key) {
        Ok(raw) => matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(std::env::VarError::NotPresent) => false,
        Err(e) => {
            warn!(key, error = %e, "cannot read an env flag; treating it as unset");
            false
        }
    }
}

/// 钩子脚本超时；`None` 表示不限时。
fn script_timeout() -> Option<Duration> {
    let default = DEFAULT_SCRIPT_TIMEOUT_SECS;
    let secs = match std::env::var(SCRIPT_TIMEOUT_ENV) {
        Ok(raw) => raw.trim().parse::<u64>().unwrap_or_else(|_| {
            warn!(
                value = %raw,
                default,
                "invalid PECO_START_SCRIPT_TIMEOUT_SECS; using the default"
            );
            default
        }),
        Err(std::env::VarError::NotPresent) => default,
        Err(e) => {
            warn!(error = %e, "cannot read PECO_START_SCRIPT_TIMEOUT_SECS; using the default");
            default
        }
    };
    (secs > 0).then(|| Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::db::conversations::CreateConversationParams;
    use crate::test_env::{ENV_LOCK, EnvVar};

    /// 用例里的 Peco 空间 id；真实值由记录文件派生，投递目标与它无关。
    const PECO_WS_ID: &str = "ws_peco";

    /// 假投递端：记下每次投递的目标与正文，按预设结论回答。
    struct FakeSink {
        calls: Mutex<Vec<(WakeTarget, String)>>,
        outcome: FakeOutcome,
    }

    #[derive(Clone, Copy)]
    enum FakeOutcome {
        Delivered,
        Busy,
        Deferred,
        Skipped,
        Failed,
    }

    impl FakeSink {
        fn new(outcome: FakeOutcome) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                outcome,
            }
        }

        fn calls(&self) -> Vec<(WakeTarget, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl DeliverySink for FakeSink {
        /// 启动序列不参与认领，用不到这道门控。
        async fn is_busy(&self, _target: &WakeTarget) -> bool {
            false
        }

        async fn deliver(&self, target: &WakeTarget, text: String) -> Delivery {
            self.calls.lock().unwrap().push((target.clone(), text));
            match self.outcome {
                FakeOutcome::Delivered => Delivery::Delivered,
                FakeOutcome::Busy => Delivery::Busy,
                FakeOutcome::Deferred => Delivery::Deferred,
                FakeOutcome::Skipped => Delivery::Skipped,
                FakeOutcome::Failed => Delivery::Failed("provider_error".to_string()),
            }
        }
    }

    /// 一套不碰真空间的夹具：临时数据根 + 空库 + 假投递端。
    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        pool: SqlitePool,
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(home.join(BOOT_DIR_NAME)).unwrap();
        let url = format!("sqlite:{}/test.db?mode=rwc", home.display());
        let pool = crate::db::connect(&url).await.unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        Fixture {
            _dir: dir,
            home,
            pool,
        }
    }

    fn boot_path(fixture: &Fixture, name: &str) -> PathBuf {
        fixture.home.join(BOOT_DIR_NAME).join(name)
    }

    fn write_boot(fixture: &Fixture, name: &str, body: &str) -> PathBuf {
        let path = boot_path(fixture, name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn enabled() -> BootOptions {
        BootOptions {
            disabled: false,
            script_timeout: Some(Duration::from_secs(30)),
        }
    }

    async fn run_sequence(fixture: &Fixture, sink: &FakeSink) -> BootReport {
        run(
            &BootPaths::new(&fixture.home),
            &enabled(),
            &fixture.pool,
            PECO_WS_ID,
            sink,
        )
        .await
    }

    /// 三种文件名各自落到正确的会话，查不到会话则没有目标。
    #[tokio::test]
    async fn a_boot_file_name_decides_the_target() {
        let fixture = fixture().await;
        conversations::insert(
            &fixture.pool,
            &CreateConversationParams {
                id: "c_known".to_string(),
                workspace_id: "ws_other".to_string(),
                agent_id: None,
                agent_name: "@master".to_string(),
                title: "t".to_string(),
            },
        )
        .await
        .unwrap();

        assert_eq!(
            resolve_target(&fixture.pool, PECO_WS_ID, "peco")
                .await
                .unwrap(),
            Some(WakeTarget::space(PECO_WS_ID))
        );
        assert_eq!(
            resolve_target(&fixture.pool, PECO_WS_ID, "ws_other")
                .await
                .unwrap(),
            Some(WakeTarget::space("ws_other"))
        );
        assert_eq!(
            resolve_target(&fixture.pool, PECO_WS_ID, "c_known")
                .await
                .unwrap(),
            Some(WakeTarget::conversation("ws_other", "c_known")),
            "会话 id 要按库里归属的空间落点"
        );
        assert_eq!(
            resolve_target(&fixture.pool, PECO_WS_ID, "c_missing")
                .await
                .unwrap(),
            None,
            "不认识的 id 不该给出目标"
        );
    }

    /// 会话查不到就保留文件：为猜出来的 id 投递会凭空造出空会话。
    #[tokio::test]
    async fn an_unknown_conversation_keeps_the_file() {
        let fixture = fixture().await;
        let path = write_boot(&fixture, "7d1c0d0e-0000-4000-8000-000000000000.md", "在吗");
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        assert!(sink.calls().is_empty(), "没有目标就不该调投递端");
        assert!(path.exists(), "目标不存在的文件要留到下次启动");
        assert_eq!(
            report,
            BootReport {
                delivered: 0,
                kept: 1
            }
        );
    }

    /// 空正文保留：空消息会起一轮没有内容的白跑，删掉又等于用户白写了个文件。
    #[tokio::test]
    async fn an_empty_message_keeps_the_file() {
        let fixture = fixture().await;
        let path = write_boot(&fixture, "peco.md", "  \n\t\n");
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        assert!(sink.calls().is_empty(), "空正文不该起一轮");
        assert!(path.exists());
        assert_eq!(report.kept, 1);
    }

    /// 超长按字符截断：多出的部分截掉，正文仍是完整的字符串。
    #[tokio::test]
    async fn an_over_long_message_is_truncated_by_characters() {
        let fixture = fixture().await;
        let path = write_boot(&fixture, "peco.md", &"汉".repeat(MAX_MESSAGE_CHARS + 10));
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        let calls = sink.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "汉".repeat(MAX_MESSAGE_CHARS));
        assert_eq!(calls[0].1.chars().count(), MAX_MESSAGE_CHARS);
        assert!(!path.exists(), "截断后照常投递，投出去就删");
        assert_eq!(report.delivered, 1);
    }

    /// 超过字节上限的文件只读上限那一段，正文照样不超过字符上限。
    ///
    /// 上限之外故意放一个坏字节：整份读进来就会因非 UTF-8 放弃投递，
    /// 只有先看长度、按字节限量读才投得出去。
    #[tokio::test]
    async fn a_boot_file_over_the_byte_limit_is_read_only_up_to_it() {
        let fixture = fixture().await;
        let path = boot_path(&fixture, "peco.md");
        let mut body = "汉".repeat(MAX_MESSAGE_CHARS * 2).into_bytes();
        body.push(0xFF);
        std::fs::write(&path, &body).unwrap();
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        let calls = sink.calls();
        assert_eq!(calls.len(), 1, "被字节上限切开的正文照常投递");
        assert_eq!(calls[0].1.chars().count(), MAX_MESSAGE_CHARS);
        assert_eq!(calls[0].1, "汉".repeat(MAX_MESSAGE_CHARS));
        assert!(!path.exists(), "投出去就删");
        assert_eq!(report.delivered, 1);
    }

    /// 投递成功才删文件：`Delivered` 是消息已经进了会话的唯一证据。
    #[tokio::test]
    async fn a_delivered_message_removes_its_file() {
        let fixture = fixture().await;
        let path = write_boot(&fixture, "ws_other.md", "起一轮");
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        assert!(!path.exists(), "投出去的消息不该留到下次再投一遍");
        assert_eq!(sink.calls()[0].0, WakeTarget::space("ws_other"));
        assert_eq!(
            report,
            BootReport {
                delivered: 1,
                kept: 0
            }
        );
    }

    /// 没投出去的四种结局一律保留：让路与失败都还有下次启动可重试，删了就丢。
    #[tokio::test]
    async fn an_undelivered_message_keeps_its_file() {
        for outcome in [
            FakeOutcome::Busy,
            FakeOutcome::Deferred,
            FakeOutcome::Skipped,
            FakeOutcome::Failed,
        ] {
            let fixture = fixture().await;
            let path = write_boot(&fixture, "peco.md", "再来一次");
            let sink = FakeSink::new(outcome);

            let report = run_sequence(&fixture, &sink).await;

            assert_eq!(sink.calls().len(), 1);
            assert!(path.exists(), "没投出去的文件必须保留");
            assert_eq!(
                report,
                BootReport {
                    delivered: 0,
                    kept: 1
                }
            );
        }
    }

    /// 关停开关跳过的是整段序列：钩子不跑，文件全留着。
    #[tokio::test]
    async fn disabling_the_sequence_skips_the_hook_and_the_files() {
        let fixture = fixture().await;
        let path = write_boot(&fixture, "peco.md", "别跑");
        let hook = boot_path(&fixture, PRE_START_SCRIPT);
        std::fs::write(&hook, "echo ran > hook.out\n").unwrap();
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let options = BootOptions {
            disabled: true,
            ..enabled()
        };
        let report = run(
            &BootPaths::new(&fixture.home),
            &options,
            &fixture.pool,
            PECO_WS_ID,
            &sink,
        )
        .await;

        assert!(sink.calls().is_empty(), "整段跳过时不该有任何投递");
        assert!(path.exists());
        assert!(
            !fixture.home.join("hook.out").exists(),
            "跳过的是整段序列，钩子也不该跑"
        );
        assert_eq!(report, BootReport::default());
    }

    /// 钩子在扫描之前跑：cwd 是数据根，输出进 logs/user_start.log，脚本本身留着。
    #[tokio::test]
    async fn the_hook_runs_before_the_scan_and_is_kept() {
        let fixture = fixture().await;
        let hook = boot_path(&fixture, PRE_START_SCRIPT);
        // 钩子自己再写一个启动文件：它先跑，扫描才看得见这个文件。
        std::fs::write(
            &hook,
            "echo hook-ran > hook.out\necho to-log\necho to-stderr >&2\n\
             echo hook-boot > boot/ws_hook.md\n",
        )
        .unwrap();
        write_boot(&fixture, "peco.md", "投我");
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        assert_eq!(
            std::fs::read_to_string(fixture.home.join("hook.out"))
                .unwrap()
                .trim(),
            "hook-ran",
            "钩子的 cwd 必须是数据根"
        );
        let log =
            std::fs::read_to_string(fixture.home.join("logs").join("user_start.log")).unwrap();
        assert!(log.contains("to-log"), "stdout 要进日志：{log}");
        assert!(log.contains("to-stderr"), "stderr 也要进日志：{log}");
        assert!(hook.exists(), "钩子是配置，不是一次性消息");

        let targets: Vec<WakeTarget> = sink.calls().into_iter().map(|(t, _)| t).collect();
        assert!(
            targets.contains(&WakeTarget::space("ws_hook")),
            "扫描必须发生在钩子之后：{targets:?}"
        );
        assert_eq!(report.delivered, 2);
    }

    /// 钩子不跟随符号链接：链到别的脚本上不该被执行，链接本身留着。
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_hook_is_skipped_and_kept() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let fixture = fixture().await;
        let outside = fixture.home.join("outside.sh");
        // 带 shebang：被直接 exec 才跑得起来，否则「没执行」分不清是不跟随还是起不来。
        std::fs::write(&outside, "#!/bin/sh\necho hook-ran > hook.out\n").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = boot_path(&fixture, PRE_START_SCRIPT);
        symlink(&outside, &hook).unwrap();
        let sink = FakeSink::new(FakeOutcome::Delivered);

        let report = run_sequence(&fixture, &sink).await;

        assert!(
            !fixture.home.join("hook.out").exists(),
            "符号链接钩子不该被执行"
        );
        assert!(
            std::fs::symlink_metadata(&hook)
                .unwrap()
                .file_type()
                .is_symlink(),
            "跳过的是执行，钩子文件要保留"
        );
        assert_eq!(report, BootReport::default());
    }

    /// 只看普通 `.md` 文件，按文件名排序。
    #[tokio::test]
    async fn only_regular_markdown_files_are_scanned() {
        let fixture = fixture().await;
        std::fs::create_dir_all(boot_path(&fixture, "nested.md")).unwrap();
        write_boot(&fixture, "note.txt", "不是 md");
        write_boot(&fixture, "b.md", "第二条");
        write_boot(&fixture, "a.md", "第一条");

        let names: Vec<String> = boot_files(&fixture.home.join(BOOT_DIR_NAME))
            .await
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(names, vec!["a.md".to_string(), "b.md".to_string()]);
    }

    /// 符号链接不是普通文件：链到数据根之外的 `.md` 不该被当成待投递消息读进会话，
    /// 链接与它的目标都要留着。
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_boot_file_is_skipped_and_both_files_are_kept() {
        use std::os::unix::fs::symlink;

        // 目标刻意放在数据根之外的独立目录里：正是「不该被读进会话、再被删掉」的那类文件。
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("outside.md");
        std::fs::write(&target, "别投我").unwrap();

        let fixture = fixture().await;
        let link = boot_path(&fixture, "peco.md");
        symlink(&target, &link).unwrap();
        let sink = FakeSink::new(FakeOutcome::Delivered);

        assert!(
            boot_files(&fixture.home.join(BOOT_DIR_NAME))
                .await
                .is_empty(),
            "符号链接不该进待投递清单"
        );

        let report = run_sequence(&fixture, &sink).await;

        assert!(sink.calls().is_empty(), "符号链接不该被投递");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "跳过投递不等于删链接"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "别投我",
            "链接指向的文件要留在原地、内容不动"
        );
        assert_eq!(
            report,
            BootReport::default(),
            "扫描期跳过的条目既不算投递也不算 kept"
        );
    }

    #[test]
    fn truncate_chars_keeps_utf8_boundaries() {
        assert_eq!(truncate_chars("中文abc", 2), "中文");
        assert_eq!(truncate_chars("中文abc", 99), "中文abc");
        assert_eq!(truncate_chars("中文abc", 0), "");
    }

    /// 两个开关的解析口径：只有约定里的取值算置位；超时 `0` 不限时，非法值退回默认。
    #[test]
    fn the_env_switches_parse_as_documented() {
        let _serial = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        for raw in ["1", "true", "TRUE", "yes", "on", " On "] {
            let _env = EnvVar::set(DISABLE_ENV, raw);
            assert!(env_flag(DISABLE_ENV), "{raw} 应当算置位");
        }
        for raw in ["0", "false", "no", "off", ""] {
            let _env = EnvVar::set(DISABLE_ENV, raw);
            assert!(!env_flag(DISABLE_ENV), "{raw} 不该算置位");
        }

        {
            let _env = EnvVar::set(SCRIPT_TIMEOUT_ENV, "7");
            assert_eq!(script_timeout(), Some(Duration::from_secs(7)));
        }
        {
            let _env = EnvVar::set(SCRIPT_TIMEOUT_ENV, "0");
            assert_eq!(script_timeout(), None, "0 = 不限时");
        }
        {
            let _env = EnvVar::set(SCRIPT_TIMEOUT_ENV, "nonsense");
            assert_eq!(
                script_timeout(),
                Some(Duration::from_secs(DEFAULT_SCRIPT_TIMEOUT_SECS)),
                "非法值退回默认"
            );
        }
    }
}
