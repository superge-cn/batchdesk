//! Desktop task queue (design 01 §4.1/§4.3/§6, design 12 §3).
//!
//! One worker drains queued apply/undo jobs. The queue owns state transitions,
//! pause/cancel flags and `task://*` event delivery; domain execution stays in
//! `kernel`. Events are emitted through a callback so the queue can be tested
//! without a running Tauri application.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kernel::apply::{
    apply_plan, undo_plan_with_ports, ApplyContext, ApplyEntryReport, ApplyOptions, ApplyReport,
    ApplyState, ApplyStatus, UndoPorts, MAX_ENTRY_CONCURRENCY,
};
use kernel::config::AutoOrNumber;
use kernel::encoding::TranscodeRewriter;
use kernel::error::KernelError;
use kernel::fs::{CaseSense, FsAdapter as _};
use kernel::journal::{FsOp, JournalStore};
use kernel::license::LicenseService;
use kernel::path::ProtectedDir;
use kernel::plan::PlanDocument;
use kernel::progress::{CancelToken, ProgressEvent, ProgressPhase, ProgressSink};
use platform::diaglog::{opts_from_env, DiagnosticEvent, DiagnosticLog, Level};
use platform::fs::{now_rfc3339, rfc3339_days_ago, CliFsAdapter};
use platform::ids::new_ulid;
use platform::journal::FileJournal;
use platform::oplog::{OperationLogRecord, SqliteOperationLog};
use platform::retention::DEFAULT_RETENTION_DAYS;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub type EventEmitter = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub const EVENT_PROGRESS: &str = "task://progress";
pub const EVENT_STATE: &str = "task://state";
pub const EVENT_DONE: &str = "task://done";

/// 进度推送合帧窗口：取方案 9.1「进度刷新节流 100–200 ms」区间下限；
/// 合帧由壳层负责（设计 01 §3.2）。状态迁移与 `task://done` 不合帧。
const PROGRESS_COALESCE_WINDOW: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Cancelling,
    /// 应用异常退出后由启动恢复加载；必须由用户选择续跑/回滚/放弃，不自动执行。
    Interrupted,
    Completed,
    PartialFailed,
    Failed,
    Cancelled,
}

impl TaskState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::PartialFailed | Self::Failed | Self::Cancelled
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub task_id: String,
    /// 被处理计划的功能码（`f12`／`c09`…），不承担执行/回滚判别。
    pub kind: String,
    /// 任务类别。旧 S03 快照没有该字段，按 `Apply` 处理，不能因此拒绝加载队列。
    #[serde(default)]
    pub job: TaskJob,
    pub state: TaskState,
    pub phase: ProgressPhase,
    pub done: u64,
    pub total: u64,
    /// 任务对应的 planId：任务列表要能直接走到「撤销」（撤销按 plan 走共享 Journal），
    /// 没有它就只能展示与取消。旧快照没有该字段，反序列化按 None 处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// 条目内进度（字节，ADR-0100）：当前条目已处理／总字节。
    /// `None` 表示当前没有条目内进度（条目边界事件会清掉它）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_done: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_total: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPage {
    pub items: Vec<TaskSummary>,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub summary: TaskSummary,
    pub entries: Vec<ApplyEntryReport>,
}

#[derive(Clone)]
pub struct TaskPaths {
    pub quarantine_dir: PathBuf,
    pub journal_path: PathBuf,
    /// 未完成任务快照（S03）：只落非终态任务，重启后标记为 interrupted。
    pub queue_path: PathBuf,
    /// C17a 操作日志（审计轨）SQLite 路径（设计 10 §1、ADR-0013）。
    pub oplog_path: PathBuf,
    /// 诊断日志（运行轨）JSONL 路径（设计 10 §1、ADR-0091）。
    pub diag_log_path: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtectedSource {
    /// protectedDirs 来自 planOperation 的显式参数，预览快照即权威。
    #[default]
    Params,
    /// protectedDirs 来自 ConfigDocument.security.protectedDirs；
    /// apply 前若配置变化则旧预览失效（S02 名单变更重算）。
    Config,
}

/// 任务类别：执行还是按 Journal 回滚。`TaskSummary.kind` 装的是**被处理计划的功能码**
/// （设计 01 §2.1），不能用来判别——界面曾长期按 `kind === "undo"` 判别，而壳层从不
/// 发出那个值，于是回滚任务照样提供「重试失败项」与二次「撤销」，两者都被壳层拒。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskJob {
    /// 执行计划（含 retryTask 派生的重跑任务）。
    #[default]
    Apply,
    /// 按共享 Journal 回滚（终态，不可二次回滚）。
    Undo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPlan {
    pub plan: PlanDocument,
    pub protected_dirs: Vec<ProtectedDir>,
    pub case_sense: CaseSense,
    #[serde(default)]
    pub protected_source: ProtectedSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "job", rename_all = "camelCase")]
pub enum StoredJob {
    Apply {
        plan: StoredPlan,
        #[serde(default)]
        options: ApplyOptions,
    },
    Undo {
        plan_id: String,
    },
}

impl StoredJob {
    fn plan_id(&self) -> String {
        match self {
            Self::Apply { plan, .. } => plan.plan.plan_id.clone(),
            Self::Undo { plan_id } => plan_id.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedTask {
    summary: TaskSummary,
    job: StoredJob,
    #[serde(default)]
    entries: Vec<ApplyEntryReport>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedQueue {
    #[serde(default)]
    tasks: Vec<PersistedTask>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecoveryAction {
    Resume,
    Rollback,
    Discard,
}

#[derive(Default)]
struct TaskControl {
    cancel: AtomicBool,
    pause: AtomicBool,
}

impl CancelToken for TaskControl {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl TaskControl {
    fn wait_while_paused(&self) {
        while self.pause.load(Ordering::SeqCst) && !self.cancel.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// D1：桌面壳的断线重试端口。退避等待切成 20ms 片以响应取消；次数耗尽后把任务
/// 切到 `paused` 并给出可操作提示，阻塞到用户点「继续」（或取消）。
struct TaskNetworkRetry {
    inner: Arc<Inner>,
    task_id: String,
    control: Arc<TaskControl>,
}

impl kernel::retry::NetworkRetry for TaskNetworkRetry {
    fn wait(&self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        while Instant::now() < deadline {
            if self.control.cancel.load(Ordering::SeqCst) {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
        !self.control.cancel.load(Ordering::SeqCst)
    }

    fn pause(&self, error: &KernelError) -> kernel::retry::PauseAction {
        self.inner
            .auto_pause(&self.task_id, &fatal_pause_message(error));
        self.control.wait_while_paused();
        if self.control.cancel.load(Ordering::SeqCst) {
            kernel::retry::PauseAction::Cancel
        } else {
            kernel::retry::PauseAction::Resumed
        }
    }
}

/// ADR-0093：端口名保留 `NetworkRetry`，但它承载的是**致命错误暂停**——
/// 网络断线（E2005，退避 3 次后暂停）与磁盘满（E2004，第一次就暂停）共用。
/// 两种都必须给出**可操作**的下一步动作，而不是把任务判死。
fn fatal_pause_message(error: &KernelError) -> String {
    match error.code.as_str() {
        "E2004" => format!(
            "磁盘空间不足（{}）；已暂停，清理空间后点继续",
            error.message
        ),
        _ => format!(
            "网络路径在 3 次退避重试后仍不可达（{}）；已暂停，恢复网络后点继续",
            error.message
        ),
    }
}

/// 合帧状态（每任务）：kernel 逐条上报进度，壳层按窗口合并 `task://progress` 推送。
/// `TaskSummary` 仍逐条更新，被合帧的计数通过 `getTask`/终态事件可达。
#[derive(Default)]
struct ProgressGate {
    last_emit: Option<Instant>,
    last_phase: Option<ProgressPhase>,
    /// 窗口内被合帧的最新事件；阶段迁移或任务收尾时先于新阶段/终态事件补发。
    pending: Option<ProgressEvent>,
}

struct TaskRecord {
    summary: TaskSummary,
    plan_id: String,
    control: Arc<TaskControl>,
    entries: Vec<ApplyEntryReport>,
    job: StoredJob,
    /// 由启动恢复加载时记录崩溃前状态；`None` 表示当前进程新建的正常任务。
    recoverable_from: Option<TaskState>,
    progress_gate: ProgressGate,
}

struct QueueState {
    tasks: HashMap<String, TaskRecord>,
    order: Vec<String>,
}

struct Inner {
    state: Mutex<QueueState>,
    /// 串行化"取快照 + 原子写"，避免 worker 与命令线程交错写入导致旧快照覆盖新快照。
    persist_lock: Mutex<()>,
    paths: TaskPaths,
    emit: EventEmitter,
    /// LicenseService 注入（方案 13.8：接口不变、只换实现）。
    license: Arc<dyn LicenseService>,
    /// C17a 操作日志连接；`None` 表示打开失败/高版本（E1007），审计轨降级，
    /// 批处理不受阻（ADR-0013）。
    oplog: Mutex<Option<SqliteOperationLog>>,
    /// 诊断日志（运行轨，ADR-0091）：尽力而为，写失败不阻断批处理。
    diag: DiagnosticLog,
    /// `logging.logFullPaths`（03 §4.1）读取口；默认 false，写入前实时取值。
    log_full_paths: Arc<dyn Fn() -> bool + Send + Sync>,
    /// `performance.concurrency`（设计 03 §6.7）读取口：**任务派发时**取值，
    /// 运行中调整只影响尚未派发的条目（方案 §7.10）。
    performance_concurrency: Arc<dyn Fn() -> Option<AutoOrNumber> + Send + Sync>,
}

struct Job {
    task_id: String,
    kind: StoredJob,
    /// 崩溃时处于 cancelling 的任务，续跑实际是继续回滚；成功后终态记 cancelled。
    cancel_after_rollback: bool,
    /// C10 解密密码（ADR-0074）：**只在这个运行期结构里**，不进 `StoredJob`
    /// （它会被 `PersistedQueue` 序列化写盘）、不进任务快照。因此崩溃恢复与手动
    /// 重试都拿不到密码，加密包任务会以 E3008 失败并要求重新预览——这是"秘密不落盘"
    /// 的必然代价，不是缺陷。
    secret: Option<String>,
}

pub struct TaskQueue {
    inner: Arc<Inner>,
    sender: mpsc::Sender<Job>,
}

struct JobSink {
    inner: Arc<Inner>,
    task_id: String,
    control: Arc<TaskControl>,
}

impl ProgressSink for JobSink {
    fn report(&self, event: ProgressEvent) {
        self.inner.record_progress(&self.task_id, &event);
        self.control.wait_while_paused();
    }
}

struct JobResult {
    state: TaskState,
    report: ApplyReport,
    message: Option<String>,
}

impl TaskQueue {
    /// 唯一构造器即注入口（方案 13.8：接口不变、只换实现）：
    /// - `license`：单机版注入 AlwaysAllow，商业版/QuotaBased 只换注入实现；
    /// - `log_full_paths`：`logging.logFullPaths` 读取口（03 §4.1，默认 false）；
    /// - `performance_concurrency`：`performance.concurrency` 读取口（设计 03 §6.7），
    ///   派发时取值（方案 §7.10 的「新设置将在下一批生效」）。
    ///
    /// 诊断日志（运行轨，ADR-0091）由本构造器按 `paths.diag_log_path` 打开，
    /// 句柄经 [`Self::diag_handle`] 交回装配层，命令层与任务队列同一条轨。
    pub fn with_license(
        paths: TaskPaths,
        emit: EventEmitter,
        license: Arc<dyn LicenseService>,
        log_full_paths: Arc<dyn Fn() -> bool + Send + Sync>,
        performance_concurrency: Arc<dyn Fn() -> Option<AutoOrNumber> + Send + Sync>,
    ) -> Self {
        let _ = std::fs::create_dir_all(&paths.quarantine_dir);
        // 崩溃残留：隔离目录里上一进程留下的 `.batchdesk-copy-*` 中间态文件
        // 不在 Journal 里，保留期清理看不见；启动时按写入 PID 是否存活清理。
        let _ = platform::fs::cleanup_abandoned_copy_temps(&paths.quarantine_dir);
        if let Some(parent) = paths.journal_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(parent) = paths.queue_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let diag = DiagnosticLog::open(paths.diag_log_path.clone(), opts_from_env());
        let oplog = match SqliteOperationLog::open(paths.oplog_path.clone()) {
            Ok((log, warning)) => {
                if let Some(warning) = warning {
                    diag_event(
                        &diag,
                        Level::Warn,
                        "oplog",
                        Some(&warning.code),
                        None,
                        &warning.message,
                    );
                }
                Some(log)
            }
            Err(error) => {
                // 只记 code/message：`detail` 含库文件完整路径，按设计 10 §3 不进诊断轨。
                diag_event(
                    &diag,
                    Level::Warn,
                    "oplog",
                    Some(&error.code),
                    None,
                    &error.message,
                );
                None
            }
        };
        let mut loaded = load_queue(&paths.queue_path);
        let mut tasks = HashMap::new();
        let mut order = Vec::new();
        for persisted in loaded.tasks.drain(..) {
            let plan_id = persisted.job.plan_id();
            let mut summary = persisted.summary;
            // 旧快照没有 planId：从 job 补回，任务列表才能走到撤销。
            summary.plan_id = Some(plan_id.clone());
            // 同理，升级前的快照没有 `job` 字段：以 StoredJob 为准重算，
            // 否则中断的**回滚**任务会被当成执行任务，界面又给出重试与二次撤销。
            summary.job = match &persisted.job {
                StoredJob::Apply { .. } => TaskJob::Apply,
                StoredJob::Undo { .. } => TaskJob::Undo,
            };
            let interrupted_from = summary.state;
            summary.state = TaskState::Interrupted;
            summary.finished_at = None;
            summary.message = Some(
                "application exited before completion; choose resume, rollback, or discard"
                    .to_string(),
            );
            order.push(summary.task_id.clone());
            tasks.insert(
                summary.task_id.clone(),
                TaskRecord {
                    summary,
                    plan_id,
                    control: Arc::new(TaskControl::default()),
                    entries: persisted.entries,
                    job: persisted.job,
                    recoverable_from: Some(interrupted_from),
                    progress_gate: ProgressGate::default(),
                },
            );
        }
        let inner = Arc::new(Inner {
            state: Mutex::new(QueueState { tasks, order }),
            persist_lock: Mutex::new(()),
            paths,
            emit,
            license,
            oplog: Mutex::new(oplog),
            diag,
            log_full_paths,
            performance_concurrency,
        });
        let (sender, receiver) = mpsc::channel::<Job>();
        let worker = Arc::clone(&inner);
        thread::Builder::new()
            .name("batchdesk-task-queue".to_string())
            .spawn(move || worker_loop(worker, receiver))
            .expect("failed to start task queue worker");
        Self { inner, sender }
    }

    /// 诊断日志句柄（运行轨，ADR-0091）：装配层拿它给命令层写诊断，与任务队列同一条轨。
    pub fn diag_handle(&self) -> DiagnosticLog {
        self.inner.diag.clone()
    }

    pub fn enqueue_apply(
        &self,
        plan: StoredPlan,
        options: ApplyOptions,
        secret: Option<String>,
    ) -> String {
        let task_id = new_ulid(&format!("task:apply:{}", plan.plan.plan_id));
        let job = StoredJob::Apply { plan, options };
        let total = match &job {
            StoredJob::Apply { plan, .. } => plan.plan.entries.len() as u64,
            StoredJob::Undo { .. } => 0,
        };
        self.insert(&task_id, job, total, None, secret);
        task_id
    }

    pub fn enqueue_undo(&self, plan_id: String) -> String {
        let task_id = new_ulid(&format!("task:undo:{plan_id}"));
        let total = FileJournal::open(self.inner.paths.journal_path.clone())
            .and_then(|journal| journal.entries_for_plan(&plan_id))
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry.status == kernel::journal::JournalStatus::Applied)
                    .count() as u64
            })
            .unwrap_or(0);
        self.insert(
            &task_id,
            StoredJob::Undo {
                plan_id: plan_id.clone(),
            },
            total,
            None,
            None,
        );
        task_id
    }

    /// C16 手动重试（设计 01 §6、方案 §7.6）：仅对终态 `partial-failed`/`failed`
    /// 的 apply 任务生效；默认重试全部失败条目，`entryIds` 限定子集（必须都是
    /// 失败条目）。生成**新 taskId** 引用原 planId，原任务保持终态不复活；
    /// Journal 已 applied 的条目幂等排除，保证不重复已完成项。
    pub fn retry(
        &self,
        task_id: &str,
        entry_ids: Option<Vec<String>>,
    ) -> Result<String, KernelError> {
        let (plan, options, failed_ids) = {
            let state = self.inner.state.lock().unwrap();
            let record = state.tasks.get(task_id).ok_or_else(|| {
                KernelError::new("E1001", "task not found", Some(task_id.to_string()), false)
            })?;
            match (&record.summary.state, &record.job) {
                (
                    TaskState::PartialFailed | TaskState::Failed,
                    StoredJob::Apply { plan, options },
                ) => {
                    let failed: BTreeSet<String> = record
                        .entries
                        .iter()
                        .filter(|entry| entry.status == ApplyStatus::Failed)
                        .map(|entry| entry.entry_id.clone())
                        .collect();
                    (plan.clone(), options.clone(), failed)
                }
                (TaskState::PartialFailed | TaskState::Failed, _) => {
                    return Err(KernelError::invalid_params(
                        "only failed apply tasks can be retried; re-run undo from the journal",
                    ));
                }
                _ => {
                    return Err(KernelError::invalid_params(
                        "only terminal partial-failed or failed tasks can be retried",
                    ));
                }
            }
        };
        let selected: BTreeSet<String> = match entry_ids {
            Some(ids) => {
                if failed_ids.is_empty() || ids.is_empty() {
                    return Err(KernelError::invalid_params("no failed entries to retry"));
                }
                for id in &ids {
                    if !failed_ids.contains(id) {
                        return Err(KernelError::invalid_params(format!(
                            "entry {id} is not a failed entry of task {task_id}"
                        )));
                    }
                }
                ids.into_iter().collect()
            }
            None if failed_ids.is_empty() => {
                // 编排级失败（如 Journal 不可写）：报告无条目级失败，重跑全部条目。
                plan.plan
                    .entries
                    .iter()
                    .map(|entry| entry.entry_id.clone())
                    .collect()
            }
            None => failed_ids,
        };
        let applied = applied_entry_ids(&self.inner.paths, &plan.plan.plan_id).unwrap_or_default();
        let selected: BTreeSet<String> = selected
            .into_iter()
            .filter(|entry_id| !applied.contains(entry_id))
            .collect();
        if selected.is_empty() {
            return Err(KernelError::invalid_params(
                "no failed entries left to retry; applied entries are skipped",
            ));
        }
        let mut retried = plan;
        retried
            .plan
            .entries
            .retain(|entry| selected.contains(&entry.entry_id));
        retried.plan.stats.total = retried.plan.entries.len();
        retried.plan.stats.blocked = retried
            .plan
            .entries
            .iter()
            .filter(|entry| entry.blocked.is_some())
            .count();
        let total = retried.plan.entries.len() as u64;
        let job = StoredJob::Apply {
            plan: retried,
            options,
        };
        let retry_task_id = new_ulid(&format!("task:retry:{task_id}"));
        self.insert(
            &retry_task_id,
            job,
            total,
            Some(format!("retry of task {task_id}")),
            // 重试拿不到密码（ADR-0074 §5.1）：加密包任务重试会以 E3008 失败，
            // 需要重新预览。留着旧秘密反而会让"重试"读到过期密码。
            None,
        );
        Ok(retry_task_id)
    }

    fn insert(
        &self,
        task_id: &str,
        job: StoredJob,
        total: u64,
        message: Option<String>,
        secret: Option<String>,
    ) -> String {
        let plan_id = job.plan_id();
        let (kind, job_kind) = match &job {
            StoredJob::Apply { plan, .. } => (plan.plan.kind.clone(), TaskJob::Apply),
            StoredJob::Undo { plan_id } => {
                (journal_plan_kind(&self.inner.paths, plan_id), TaskJob::Undo)
            }
        };
        let summary = TaskSummary {
            task_id: task_id.to_string(),
            kind,
            job: job_kind,
            state: TaskState::Queued,
            phase: ProgressPhase::Queued,
            done: 0,
            total,
            plan_id: Some(plan_id.clone()),
            started_at: None,
            finished_at: None,
            message,
            entry_done: None,
            entry_total: None,
        };
        {
            let mut state = self.inner.state.lock().unwrap();
            state.tasks.insert(
                task_id.to_string(),
                TaskRecord {
                    summary,
                    plan_id: plan_id.clone(),
                    control: Arc::new(TaskControl::default()),
                    entries: Vec::new(),
                    job: job.clone(),
                    recoverable_from: None,
                    progress_gate: ProgressGate::default(),
                },
            );
            state.order.push(task_id.to_string());
        }
        self.inner.persist();
        self.inner.emit_state(task_id, TaskState::Queued);
        self.inner.emit_progress(ProgressEvent {
            task_id: task_id.to_string(),
            phase: ProgressPhase::Queued,
            done: 0,
            total,
            message: None,
            entry_done: None,
            entry_total: None,
        });
        if self
            .sender
            .send(Job {
                task_id: task_id.to_string(),
                kind: job,
                cancel_after_rollback: false,
                secret,
            })
            .is_err()
        {
            let report = ApplyReport {
                plan_id,
                task_id: task_id.to_string(),
                entries: Vec::new(),
                undone_by: None,
            };
            self.inner.finish(
                task_id,
                TaskState::Failed,
                report,
                Some("task queue stopped".into()),
            );
        }
        task_id.to_string()
    }

    pub fn cancel(&self, task_id: &str) {
        let (state, plan_id) = {
            let state = self.inner.state.lock().unwrap();
            let Some(record) = state.tasks.get(task_id) else {
                return;
            };
            if record.summary.state.is_terminal() || record.summary.state == TaskState::Interrupted
            {
                return;
            }
            record.control.cancel.store(true, Ordering::SeqCst);
            (record.summary.state, record.plan_id.clone())
        };
        if state == TaskState::Queued {
            let report = ApplyReport {
                plan_id,
                task_id: task_id.to_string(),
                entries: Vec::new(),
                undone_by: None,
            };
            self.inner.finish(
                task_id,
                TaskState::Cancelled,
                report,
                Some("cancelled before start".to_string()),
            );
        } else {
            self.inner.set_state(task_id, TaskState::Cancelling);
        }
    }

    pub fn pause(&self, task_id: &str) {
        {
            let state = self.inner.state.lock().unwrap();
            let Some(record) = state.tasks.get(task_id) else {
                return;
            };
            if !matches!(record.summary.state, TaskState::Queued | TaskState::Running) {
                return;
            }
            record.control.pause.store(true, Ordering::SeqCst);
        }
        self.inner.set_state(task_id, TaskState::Paused);
    }

    pub fn resume(&self, task_id: &str) {
        {
            let mut state = self.inner.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.state != TaskState::Paused {
                return;
            }
            record.control.pause.store(false, Ordering::SeqCst);
            record.summary.message = None;
        }
        self.inner.set_state(task_id, TaskState::Running);
    }

    /// S03 崩溃恢复：resume / rollback / discard。仅对 interrupted 任务有效，
    /// 不自动执行；返回需要观察的任务 ID（rollback 时是新 undo 任务）。
    pub fn recover(&self, task_id: &str, action: RecoveryAction) -> Result<String, KernelError> {
        let (job, interrupted_from, entries) = {
            let state = self.inner.state.lock().unwrap();
            let Some(record) = state.tasks.get(task_id) else {
                return Err(KernelError::new(
                    "E1001",
                    "task not found",
                    Some(task_id.to_string()),
                    false,
                ));
            };
            if record.summary.state != TaskState::Interrupted {
                return Err(KernelError::invalid_params(
                    "only interrupted tasks can be recovered",
                ));
            }
            (
                record.job.clone(),
                record.recoverable_from.unwrap_or(TaskState::Running),
                record.entries.clone(),
            )
        };
        let plan_id = job.plan_id();
        let report = ApplyReport {
            plan_id: plan_id.clone(),
            task_id: task_id.to_string(),
            entries,
            undone_by: None,
        };
        match action {
            RecoveryAction::Discard => {
                self.inner.finish(
                    task_id,
                    TaskState::Cancelled,
                    report,
                    Some(
                        "discarded after restart; applied entries remain undoable via the journal"
                            .to_string(),
                    ),
                );
                Ok(task_id.to_string())
            }
            RecoveryAction::Rollback => match &job {
                StoredJob::Undo { .. } => self.resume_interrupted(task_id, job, true),
                StoredJob::Apply { plan, .. } => {
                    let undo_id = self.enqueue_undo(plan.plan.plan_id.clone());
                    self.inner.finish(
                        task_id,
                        TaskState::Cancelled,
                        report,
                        Some(format!(
                            "rolled back after restart; follow undo task {undo_id}"
                        )),
                    );
                    Ok(undo_id)
                }
            },
            RecoveryAction::Resume => {
                if interrupted_from == TaskState::Cancelling {
                    let undo_job = StoredJob::Undo {
                        plan_id: plan_id.clone(),
                    };
                    self.resume_interrupted(task_id, undo_job, true)
                } else {
                    self.resume_interrupted(task_id, job, false)
                }
            }
        }
    }

    fn resume_interrupted(
        &self,
        task_id: &str,
        job: StoredJob,
        cancel_after_rollback: bool,
    ) -> Result<String, KernelError> {
        let (job, total) = match job {
            StoredJob::Apply { plan, options } => {
                let mut remaining = plan.clone();
                let applied = applied_entry_ids(&self.inner.paths, &plan.plan.plan_id)?;
                remaining
                    .plan
                    .entries
                    .retain(|entry| !applied.contains(&entry.entry_id));
                remaining.plan.stats.total = remaining.plan.entries.len();
                remaining.plan.stats.blocked = remaining
                    .plan
                    .entries
                    .iter()
                    .filter(|entry| entry.blocked.is_some())
                    .count();
                let total = remaining.plan.entries.len() as u64;
                if total == 0 {
                    let report = ApplyReport {
                        plan_id: plan.plan.plan_id.clone(),
                        task_id: task_id.to_string(),
                        entries: Vec::new(),
                        undone_by: None,
                    };
                    self.inner.finish(
                        task_id,
                        TaskState::Completed,
                        report,
                        Some("all entries were already completed before restart".to_string()),
                    );
                    return Ok(task_id.to_string());
                }
                (
                    StoredJob::Apply {
                        plan: remaining,
                        options,
                    },
                    total,
                )
            }
            StoredJob::Undo { plan_id } => {
                let total = applied_entry_count(&self.inner.paths, &plan_id).unwrap_or(0);
                (StoredJob::Undo { plan_id }, total)
            }
        };
        if !self.inner.mark_resumed(task_id, total) {
            return Err(KernelError::invalid_params("task is no longer interrupted"));
        }
        self.inner.persist();
        if self
            .sender
            .send(Job {
                task_id: task_id.to_string(),
                kind: job,
                cancel_after_rollback,
                // 恢复路径没有秘密可带（ADR-0074 §5.1）：加密包任务会以 E3008 失败。
                secret: None,
            })
            .is_err()
        {
            self.inner.finish(
                task_id,
                TaskState::Failed,
                ApplyReport {
                    plan_id: String::new(),
                    task_id: task_id.to_string(),
                    entries: Vec::new(),
                    undone_by: None,
                },
                Some("task queue stopped".into()),
            );
        }
        Ok(task_id.to_string())
    }

    pub fn list(&self, offset: usize, limit: usize) -> TaskPage {
        let state = self.inner.state.lock().unwrap();
        let total = state.order.len();
        let items = state
            .order
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .filter_map(|task_id| state.tasks.get(task_id))
            .map(|record| record.summary.clone())
            .collect();
        TaskPage { items, total }
    }

    pub fn get(&self, task_id: &str) -> Option<TaskDetail> {
        let state = self.inner.state.lock().unwrap();
        state.tasks.get(task_id).map(|record| TaskDetail {
            summary: record.summary.clone(),
            entries: record.entries.clone(),
        })
    }
}

impl Inner {
    /// 审计轨尽力而为（ADR-0013）：写失败/未启用时降级 stderr，不阻断批处理。
    fn write_oplog(&self, records: Vec<OperationLogRecord>) {
        if records.is_empty() {
            return;
        }
        let mut guard = self.oplog.lock().unwrap();
        let Some(oplog) = guard.as_mut() else {
            return;
        };
        if let Err(error) = oplog.append_batch(&records) {
            eprintln!("{}: {}", error.code, error.message);
        }
    }

    fn emit(&self, event: &str, payload: Value) {
        (self.emit)(event, payload);
    }

    fn emit_state(&self, task_id: &str, state: TaskState) {
        // D1 实机缺陷（2026-11-08）：断线自动暂停只发了 state，界面拿不到原因，
        // 用户只看到「已暂停」而不知道要恢复网络。状态事件带上最新的 message；
        // 恢复/继续时 message 为 None，前端据此清空旧原因。
        let message = {
            let guard = self.state.lock().unwrap();
            guard
                .tasks
                .get(task_id)
                .and_then(|record| record.summary.message.clone())
        };
        self.emit(
            EVENT_STATE,
            json!({ "taskId": task_id, "state": state, "message": message }),
        );
    }

    fn emit_progress(&self, event: ProgressEvent) {
        match serde_json::to_value(&event) {
            Ok(payload) => self.emit(EVENT_PROGRESS, payload),
            Err(_) => self.emit(
                EVENT_PROGRESS,
                json!({ "taskId": event.task_id, "phase": event.phase, "done": event.done, "total": event.total }),
            ),
        }
    }

    fn set_state(&self, task_id: &str, next: TaskState) {
        let changed = {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.state.is_terminal() || record.summary.state == next {
                false
            } else {
                record.summary.state = next;
                true
            }
        };
        if changed {
            self.emit_state(task_id, next);
        }
        self.persist();
    }

    /// D1：断线重试耗尽的自动暂停。与手动 `pauseTask` 走同一状态机，但附带原因，
    /// 让界面能显示「恢复网络后点继续」而不是一个无来由的暂停。
    fn auto_pause(&self, task_id: &str, message: &str) {
        {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.state.is_terminal() {
                return;
            }
            record.control.pause.store(true, Ordering::SeqCst);
            record.summary.state = TaskState::Paused;
            record.summary.message = Some(message.to_string());
        }
        self.emit_state(task_id, TaskState::Paused);
        self.persist();
        diag_event(
            &self.diag,
            Level::Warn,
            "task-queue",
            None,
            Some(task_id),
            message,
        );
    }

    fn mark_resumed(&self, task_id: &str, total: u64) -> bool {
        let changed = {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return false;
            };
            if record.summary.state != TaskState::Interrupted {
                false
            } else {
                record.summary.state = TaskState::Queued;
                record.summary.phase = ProgressPhase::Queued;
                record.summary.done = 0;
                record.summary.total = total;
                record.summary.finished_at = None;
                record.summary.message = Some("resumed after restart".to_string());
                record.recoverable_from = None;
                true
            }
        };
        if changed {
            self.emit_state(task_id, TaskState::Queued);
            self.emit_progress(ProgressEvent {
                task_id: task_id.to_string(),
                phase: ProgressPhase::Queued,
                done: 0,
                total,
                message: Some("resumed after restart".to_string()),
                entry_done: None,
                entry_total: None,
            });
        }
        changed
    }

    fn persist(&self) {
        let _guard = self.persist_lock.lock().unwrap();
        let snapshot = {
            let state = self.state.lock().unwrap();
            PersistedQueue {
                tasks: state
                    .order
                    .iter()
                    .filter_map(|task_id| state.tasks.get(task_id))
                    .filter(|record| !record.summary.state.is_terminal())
                    .map(|record| PersistedTask {
                        summary: record.summary.clone(),
                        job: record.job.clone(),
                        entries: record.entries.clone(),
                    })
                    .collect(),
            }
        };
        if let Err(error) = write_queue(&self.paths.queue_path, &snapshot) {
            eprintln!(
                "E9001: failed to persist the task queue: {}: {}",
                error.code, error.message
            );
        }
    }

    fn record_progress(&self, task_id: &str, event: &ProgressEvent) {
        // 合帧决策在 state 锁内完成（每任务只有 worker 单生产者，无竞争），
        // 实际推送在锁外执行；`TaskSummary` 无论是否推送都逐条更新。
        let to_emit: Vec<ProgressEvent> = {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.state.is_terminal() {
                return;
            }
            record.summary.phase = event.phase;
            // TaskSummary keeps entry totals; journaling/finalizing report phase-local counts.
            if matches!(
                event.phase,
                ProgressPhase::Queued | ProgressPhase::Executing
            ) {
                if event.entry_total.is_some() {
                    // 条目内（字节级）事件：只更新字节字段，条目计数由边界事件维护。
                    record.summary.entry_done = event.entry_done;
                    record.summary.entry_total = event.entry_total;
                } else {
                    record.summary.done = event.done;
                    record.summary.total = event.total;
                    // 条目边界：清掉上一段的字节进度，避免张冠李戴。
                    record.summary.entry_done = None;
                    record.summary.entry_total = None;
                }
            }
            record.summary.message = event.message.clone();

            let gate = &mut record.progress_gate;
            let phase_changed = gate.last_phase != Some(event.phase);
            let due = match gate.last_emit {
                Some(last) => last.elapsed() >= PROGRESS_COALESCE_WINDOW,
                None => true,
            };
            let mut out = Vec::new();
            if phase_changed {
                // 阶段迁移立即推送；窗口内被合帧的条目计数先补发，
                // 保证 journaling/finalizing 的阶段内计数不覆盖条目总量。
                if let Some(pending) = gate.pending.take() {
                    out.push(pending);
                }
                gate.last_phase = Some(event.phase);
                gate.last_emit = Some(Instant::now());
                out.push(event.clone());
            } else if due {
                gate.last_emit = Some(Instant::now());
                gate.pending = None;
                out.push(event.clone());
            } else {
                gate.pending = Some(event.clone());
            }
            out
        };
        for event in to_emit {
            self.emit_progress(event);
        }
    }

    fn finish(&self, task_id: &str, next: TaskState, report: ApplyReport, message: Option<String>) {
        let detail = message.clone();
        let (changed, pending, job) = {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.state.is_terminal() {
                return;
            }
            record.summary.state = next;
            record.summary.phase = ProgressPhase::Finalizing;
            record.summary.finished_at = Some(now_rfc3339());
            record.summary.message = message;
            record.entries = report.entries.clone();
            (
                true,
                record.progress_gate.pending.take(),
                record.summary.job,
            )
        };
        // 终态顺序（设计 01 §4.3）：窗口内合帧的计数 → state → done。
        if let Some(event) = pending {
            self.emit_progress(event);
        }
        // 快照先于事件剪枝：一旦壳层可观测到终态（state/done），恢复快照已不含该任务；
        // 否则读文件的调用方会看到"内存已终态、文件仍留非终态记录"的窗口。
        if changed {
            self.persist();
            self.emit_state(task_id, next);
            // 事件里的 `kind` 是**任务类别**（`apply`／`undo`，设计 01 §4.3），
            // 不是功能码——`summary.kind` 才是被处理计划的功能码（`c09`／`f12`），
            // 两者不可混用。取消后的「是否一并撤销」只对 apply 成立；此前这里错发
            // 功能码，前端 `kind === "apply"` 恒假，询问框成了死代码（2026-11-24 修）。
            self.emit(
                EVENT_DONE,
                json!({ "taskId": task_id, "kind": job, "summary": report }),
            );
            let (level, fallback) = match next {
                TaskState::Completed => (Level::Info, "task completed"),
                TaskState::PartialFailed => (Level::Warn, "task finished with partial failures"),
                TaskState::Failed => (Level::Warn, "task failed"),
                TaskState::Cancelled => (Level::Info, "task cancelled"),
                _ => (Level::Info, "task finished"),
            };
            // 失败终态带上错误码与计数：支持包（设计 10 §5）的「错误码统计」要有真实的
            // 码可统计，得由这里写进诊断轨，否则轨里只剩任务生命周期噪音。
            let mut fields = Map::new();
            let failed_code = report.entries.iter().find_map(|entry| {
                if entry.status != ApplyStatus::Failed {
                    return None;
                }
                entry.error.as_ref().map(|error| error.code.clone())
            });
            if let Some(code) = &failed_code {
                fields.insert("failedCode".to_string(), json!(code));
            }
            fields.insert(
                "failed".to_string(),
                json!(report
                    .entries
                    .iter()
                    .filter(|entry| entry.status == ApplyStatus::Failed)
                    .count()),
            );
            fields.insert("total".to_string(), json!(report.entries.len()));
            self.diag.log_event(
                level,
                "task-queue",
                DiagnosticEvent {
                    code: failed_code.as_deref(),
                    task_id: Some(task_id),
                    trace_id: None,
                    message: detail.as_deref().unwrap_or(fallback),
                    fields: Some(&fields),
                },
            );
        }
    }

    fn mark_started(&self, task_id: &str, paused: bool) {
        {
            let mut state = self.state.lock().unwrap();
            let Some(record) = state.tasks.get_mut(task_id) else {
                return;
            };
            if record.summary.started_at.is_none() {
                record.summary.started_at = Some(now_rfc3339());
            }
            record.summary.phase = ProgressPhase::Executing;
        }
        self.set_state(
            task_id,
            if paused {
                TaskState::Paused
            } else {
                TaskState::Running
            },
        );
        diag_event(
            &self.diag,
            Level::Info,
            "task-queue",
            None,
            Some(task_id),
            if paused {
                "task started in paused state"
            } else {
                "task started"
            },
        );
    }
}

/// 写一条诊断（ADR-0091）。`message` 必须是技术消息，调用方不得带入用户内容或
/// 路径原文（设计 10 §3 的脱敏口径）。
fn diag_event(
    diag: &DiagnosticLog,
    level: Level,
    target: &str,
    code: Option<&str>,
    task_id: Option<&str>,
    message: &str,
) {
    diag.log_event(
        level,
        target,
        DiagnosticEvent {
            code,
            task_id,
            trace_id: None,
            message,
            fields: None,
        },
    );
}

fn worker_loop(inner: Arc<Inner>, receiver: mpsc::Receiver<Job>) {
    while let Ok(job) = receiver.recv() {
        run_job(&inner, job);
    }
}

fn run_job(inner: &Arc<Inner>, job: Job) {
    let control = {
        let state = inner.state.lock().unwrap();
        let Some(record) = state.tasks.get(&job.task_id) else {
            return;
        };
        if record.summary.state.is_terminal() {
            return;
        }
        Arc::clone(&record.control)
    };

    loop {
        if control.cancel.load(Ordering::SeqCst) {
            let (plan_id, entries) = task_identity(inner, &job.task_id);
            inner.finish(
                &job.task_id,
                TaskState::Cancelled,
                ApplyReport {
                    plan_id,
                    task_id: job.task_id.clone(),
                    entries,
                    undone_by: None,
                },
                Some("cancelled before start".to_string()),
            );
            return;
        }
        if control.pause.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20));
            continue;
        }
        break;
    }

    inner.mark_started(&job.task_id, control.pause.load(Ordering::SeqCst));
    let mut result = match job.kind {
        StoredJob::Apply { plan, options } => {
            run_apply(inner, &job.task_id, &control, plan, options, job.secret)
        }
        StoredJob::Undo { plan_id } => run_undo(inner, &job.task_id, &control, &plan_id),
    };
    if job.cancel_after_rollback && result.state == TaskState::Completed {
        result.state = TaskState::Cancelled;
        result.message = Some("cancellation rollback completed after restart".to_string());
    }
    inner.finish(&job.task_id, result.state, result.report, result.message);
}

fn task_identity(inner: &Arc<Inner>, task_id: &str) -> (String, Vec<ApplyEntryReport>) {
    let state = inner.state.lock().unwrap();
    state
        .tasks
        .get(task_id)
        .map(|record| (record.plan_id.clone(), record.entries.clone()))
        .unwrap_or_default()
}

/// `edit-content` 计划的流式重写端口：c01 转码 / c02 换行 / c03 替换。
///
/// 内核执行器要求含 `edit-content` 条目的计划必须带编辑器或重写器
/// （`generic_apply.rs` 的装配校验），否则整单 E1002 失败。三个重写器都由
/// kernel 依计划参数快照构造（ADR-0056），壳层只做装配、不重算参数语义。
fn edit_content_rewriter(
    plan: &PlanDocument,
) -> Result<Option<Box<dyn kernel::generic_apply::ContentRewriter>>, KernelError> {
    if plan.kind == kernel::plan::C01_KIND {
        return Ok(Some(Box::new(TranscodeRewriter::from_plan(plan)?)));
    }
    if plan.kind == kernel::line_endings::C02_KIND {
        return Ok(Some(Box::new(
            kernel::line_endings::LineEndingRewriter::from_plan(plan)?,
        )));
    }
    if plan.kind == kernel::replace_content::C03_KIND {
        return Ok(Some(Box::new(
            kernel::replace_content::ReplaceRewriter::from_plan(plan)?,
        )));
    }
    Ok(None)
}

/// 执行期条目并发的解析（方案 §5.12：用户可调 1–16；§7.10：运行中调整只影响尚未派发的条目）。
///
/// `configured` 是设置页的 `performance.concurrency`，**派发时**读取；`requested` 是调用方
/// 随计划请求带来的 `entryConcurrency`（设计 01 §4）。手动档以设置为准并夹取到 1–16
/// （配置文件可被手工改写，执行层仍按 `validate_apply_limits` 复核）。
///
/// **自动档／未设置走介质自适应**（方案 §5.12「并发的默认值（决策）」）：
/// I/O 密集 SSD/NVMe 取 4、机械盘与网络盘取 2；CPU 密集取核数减一（上限 8）。
/// `requested` 目前没有调用方显式设置（恒为缺省 1），故不再作为自动档的取值依据。
pub fn resolve_entry_concurrency(
    configured: Option<AutoOrNumber>,
    requested: usize,
    plan: &PlanDocument,
    fs: &CliFsAdapter,
) -> usize {
    let resolved = match configured {
        Some(AutoOrNumber::Number(value)) => value.clamp(1, MAX_ENTRY_CONCURRENCY as u64) as usize,
        Some(AutoOrNumber::Auto) | None => adaptive_entry_concurrency(plan, fs, requested),
    };
    // 方案 §5.12 的队列背压规则：**超大文件（>2 GB）自动把并发降为 1–2**。
    // 它是内存背压而不是用户偏好，故对手动档同样生效（否则设了 8 就绕过了背压）。
    if kernel::apply::plan_has_huge_entry(plan) {
        let cap = kernel::apply::huge_entry_cap(plan_medium(plan, fs));
        return resolved.min(cap).max(1);
    }
    resolved
}

/// 自动档：按计划的介质与工作类别算并发默认值（方案 §5.12）。
fn adaptive_entry_concurrency(plan: &PlanDocument, fs: &CliFsAdapter, requested: usize) -> usize {
    let class = kernel::apply::plan_work_class(plan);
    let medium = plan_medium(plan, fs);
    let cpus = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    let adaptive = kernel::apply::adaptive_concurrency(medium, class, cpus);
    // 调用方显式要求更高时尊重其意图（当前无人设置，恒为缺省 1）。
    if requested > 1 {
        adaptive.max(requested.min(MAX_ENTRY_CONCURRENCY))
    } else {
        adaptive
    }
}

/// 取计划第一个可用路径问介质：优先 target（写在哪块盘上决定并发代价）。
fn plan_medium(plan: &PlanDocument, fs: &CliFsAdapter) -> kernel::fs::MediumKind {
    plan.entries
        .iter()
        .find_map(|entry| entry.target.as_deref().or(Some(entry.source.as_str())))
        .map(|path| fs.medium_kind(path))
        .unwrap_or(kernel::fs::MediumKind::Unknown)
}

fn run_apply(
    inner: &Arc<Inner>,
    task_id: &str,
    control: &Arc<TaskControl>,
    plan: StoredPlan,
    options: ApplyOptions,
    secret: Option<String>,
) -> JobResult {
    let plan_id = plan.plan.plan_id.clone();
    let adapter = CliFsAdapter::new(Some(inner.paths.quarantine_dir.clone()));
    // 方案 §7.10：并发设置在任务**派发时**读取一次——运行中的任务不改写在途批次，
    // 界面提示「新设置将在下一批生效」（设置页）。介质也要在此刻问，理由相同。
    let options = ApplyOptions {
        entry_concurrency: resolve_entry_concurrency(
            (inner.performance_concurrency)(),
            options.entry_concurrency,
            &plan.plan,
            &adapter,
        ),
        ..options
    };
    let mut journal = match FileJournal::open(inner.paths.journal_path.clone()) {
        Ok(journal) => journal,
        Err(error) => return failed_result(plan_id, task_id, error),
    };
    let sink = JobSink {
        inner: Arc::clone(inner),
        task_id: task_id.to_string(),
        control: Arc::clone(control),
    };
    // D1：apply 的 c09／通用／C10 三个执行上下文都注入同一断线重试端口。
    let network_retry = TaskNetworkRetry {
        inner: Arc::clone(inner),
        task_id: task_id.to_string(),
        control: Arc::clone(control),
    };
    // kind 路由（设计 12 §3.1，UI 接入切片）：c09 走隔离清理专用执行器，
    // c10 走 ZIP 归档专用执行器，其余走通用执行器
    // （move/copy/delete/edit-content/split/merge/csv-* 全族）。
    if plan.plan.kind == kernel::archive::C10_KIND {
        let service = platform::archive::ZipArchiveService;
        let mut context = kernel::archive::ArchiveApplyContext {
            fs: &adapter,
            license: inner.license.as_ref(),
            journal: &mut journal,
            archive: &service,
            task_id: task_id.to_string(),
            now_rfc3339: now_rfc3339(),
            protected_dirs: plan.protected_dirs.clone(),
            case_sense: plan.case_sense,
            name_rules: platform::fs::name_rules(),
            // 执行期秘密（ADR-0074）：只在内存里活到这次执行；计划与快照都不含它。
            password: secret.as_deref(),
            progress: Some(&sink),
            cancel: Some(control.as_ref()),
            network_retry: Some(&network_retry),
        };
        return match kernel::archive::apply_archive_plan(&plan.plan, &options, &mut context) {
            Ok(outcome) => JobResult {
                state: match outcome.state {
                    ApplyState::Completed => TaskState::Completed,
                    ApplyState::PartialFailed => TaskState::PartialFailed,
                    ApplyState::Failed => TaskState::Failed,
                    ApplyState::Cancelled => TaskState::Cancelled,
                },
                report: outcome.report,
                message: None,
            },
            Err(error) => failed_result(plan_id, task_id, error),
        };
    }
    if plan.plan.kind != kernel::plan::C09_KIND {
        let lister = platform::listing::FsDirectoryLister;
        // edit-content 计划的流式重写端口（c01 转码 / c02 换行 / c03 替换）：
        // 内核拒绝"含 edit-content 条目却无编辑器/重写器"的上下文（E1002），
        // 装配失败也按计划错误上报，不静默降级成"绿色完成但文件没变"。
        let rewriter = if plan
            .plan
            .entries
            .iter()
            .any(|entry| entry.action == kernel::plan::PlanAction::EditContent)
        {
            match edit_content_rewriter(&plan.plan) {
                Ok(rewriter) => rewriter,
                Err(error) => return failed_result(plan_id, task_id, error),
            }
        } else {
            None
        };
        let mut context = kernel::generic_apply::GenericApplyContext {
            fs: &adapter,
            license: inner.license.as_ref(),
            journal: &mut journal,
            task_id: task_id.to_string(),
            now_rfc3339: now_rfc3339(),
            protected_dirs: plan.protected_dirs.clone(),
            case_sense: plan.case_sense,
            progress: Some(&sink),
            cancel: Some(control.as_ref()),
            network_retry: Some(&network_retry),
            content_editor: None,
            content_rewriter: rewriter.as_deref(),
            directory_lister: Some(&lister),
        };
        return match kernel::generic_apply::apply_generic_plan(&plan.plan, &options, &mut context) {
            Ok(outcome) => JobResult {
                state: match outcome.state {
                    ApplyState::Completed => TaskState::Completed,
                    ApplyState::PartialFailed => TaskState::PartialFailed,
                    ApplyState::Failed => TaskState::Failed,
                    ApplyState::Cancelled => TaskState::Cancelled,
                },
                report: outcome.report,
                message: None,
            },
            Err(error) => failed_result(plan_id, task_id, error),
        };
    }
    let mut context = ApplyContext {
        fs: &adapter,
        license: inner.license.as_ref(),
        journal: &mut journal,
        task_id: task_id.to_string(),
        now_rfc3339: now_rfc3339(),
        protected_dirs: plan.protected_dirs,
        case_sense: plan.case_sense,
        name_rules: platform::fs::name_rules(),
        progress: Some(&sink),
        cancel: Some(control.as_ref()),
        network_retry: Some(&network_retry),
    };
    match apply_plan(&plan.plan, &options, &mut context) {
        Ok(outcome) => {
            let result = JobResult {
                state: match outcome.state {
                    ApplyState::Completed => TaskState::Completed,
                    ApplyState::PartialFailed => TaskState::PartialFailed,
                    ApplyState::Failed => TaskState::Failed,
                    ApplyState::Cancelled => TaskState::Cancelled,
                },
                report: outcome.report,
                message: None,
            };
            let forward = journal
                .entries_for_plan(&plan_id)
                .unwrap_or_default()
                .into_iter()
                .map(|entry| (entry.entry_id, fs_op_paths(&entry.forward)))
                .collect();
            log_apply_oplog(inner, task_id, &plan.plan, &result, &forward);
            result
        }
        Err(error) => {
            let result = failed_result(plan_id.clone(), task_id, error);
            log_failed_oplog(inner, task_id, &plan_id, &result);
            result
        }
    }
}

fn run_undo(
    inner: &Arc<Inner>,
    task_id: &str,
    control: &Arc<TaskControl>,
    plan_id: &str,
) -> JobResult {
    let mut journal = match FileJournal::open(inner.paths.journal_path.clone()) {
        Ok(journal) => journal,
        Err(error) => return failed_result(plan_id.to_string(), task_id, error),
    };
    let cutoff = rfc3339_days_ago(DEFAULT_RETENTION_DAYS);
    let entries = match journal.entries_for_plan(plan_id) {
        Ok(entries) => entries,
        Err(error) => return failed_result(plan_id.to_string(), task_id, error),
    };
    if entries.iter().any(|entry| entry.ts <= cutoff) {
        return failed_result(
            plan_id.to_string(),
            task_id,
            KernelError::new(
                "E9001",
                "undo window expired; run retention cleanup first",
                None,
                false,
            ),
        );
    }
    let applied_count = entries
        .iter()
        .filter(|entry| entry.status == kernel::journal::JournalStatus::Applied)
        .count();
    let adapter = CliFsAdapter::new(None);
    let sink = JobSink {
        inner: Arc::clone(inner),
        task_id: task_id.to_string(),
        control: Arc::clone(control),
    };
    // D1 补全：撤销同样注入断线重试/自动暂停端口（与 apply 共用同一实现）。
    let network_retry = TaskNetworkRetry {
        inner: Arc::clone(inner),
        task_id: task_id.to_string(),
        control: Arc::clone(control),
    };
    let ports = UndoPorts {
        task_id: Some(task_id),
        progress: Some(&sink),
        cancel: Some(control.as_ref()),
        network_retry: Some(&network_retry),
    };
    match undo_plan_with_ports(
        plan_id,
        &adapter,
        inner.license.as_ref(),
        &mut journal,
        ports,
    ) {
        Ok(outcome) => {
            let processed = outcome.reverted + outcome.failed.len();
            let state = if control.cancel.load(Ordering::SeqCst) && processed < applied_count {
                TaskState::Cancelled
            } else if outcome.failed.is_empty() {
                TaskState::Completed
            } else if outcome.reverted > 0 {
                TaskState::PartialFailed
            } else {
                TaskState::Failed
            };
            let result = JobResult {
                state,
                report: ApplyReport {
                    plan_id: plan_id.to_string(),
                    task_id: task_id.to_string(),
                    entries: outcome.entries,
                    undone_by: None,
                },
                message: if state == TaskState::Cancelled {
                    Some("cancelled during undo".to_string())
                } else {
                    None
                },
            };
            let forward = entries
                .iter()
                .map(|entry| (entry.entry_id.clone(), fs_op_paths(&entry.forward)))
                .collect();
            log_undo_oplog(inner, task_id, plan_id, &result, &forward);
            result
        }
        Err(error) => {
            let result = failed_result(plan_id.to_string(), task_id, error);
            log_failed_oplog(inner, task_id, plan_id, &result);
            result
        }
    }
}

fn failed_result(plan_id: String, task_id: &str, error: KernelError) -> JobResult {
    JobResult {
        state: TaskState::Failed,
        report: ApplyReport {
            plan_id,
            task_id: task_id.to_string(),
            entries: Vec::new(),
            undone_by: None,
        },
        message: Some(format!("{}: {}", error.code, error.message)),
    }
}

fn task_state_str(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Paused => "paused",
        TaskState::Cancelling => "cancelling",
        TaskState::Interrupted => "interrupted",
        TaskState::Completed => "completed",
        TaskState::PartialFailed => "partial-failed",
        TaskState::Failed => "failed",
        TaskState::Cancelled => "cancelled",
    }
}

fn split_path(path: &str) -> (Option<String>, Option<String>) {
    let path = Path::new(path);
    (
        path.parent()
            .map(|value| value.to_string_lossy().into_owned()),
        path.file_name()
            .map(|value| value.to_string_lossy().into_owned()),
    )
}

/// Journal forward 操作的（源，目标）路径；WriteAtomic 视为同路径替换。
fn fs_op_paths(op: &FsOp) -> (String, String) {
    match op {
        FsOp::Rename { from, to } | FsOp::Copy { from, to } | FsOp::Quarantine { from, to } => {
            (from.clone(), to.clone())
        }
        FsOp::WriteAtomic { path, .. } | FsOp::CreateDir { path } | FsOp::RemoveDir { path } => {
            (path.clone(), path.clone())
        }
    }
}

fn task_started_at(inner: &Arc<Inner>, task_id: &str) -> Option<String> {
    let state = inner.state.lock().unwrap();
    state
        .tasks
        .get(task_id)
        .and_then(|record| record.summary.started_at.clone())
}

/// C17a 记录构造（设计 10 §2、方案 §10.2 字段集；ADR-0013）。
/// 拆分列（所在目录/旧名/新名）恒写；完整路径两列仅 `logFullPaths` 开启时写。
#[allow(clippy::too_many_arguments)]
fn oplog_record(
    task_id: &str,
    plan_id: &str,
    entry_id: Option<String>,
    op_kind: &str,
    phase: &str,
    status: &str,
    code: Option<String>,
    source: Option<&str>,
    target: Option<&str>,
    overall_completed: bool,
    detail: Option<String>,
    ts: &str,
    log_full_paths: bool,
) -> OperationLogRecord {
    let (dir_name, old_name) = source.map(split_path).unwrap_or((None, None));
    let new_name = target
        .and_then(|value| Path::new(value).file_name())
        .map(|value| value.to_string_lossy().into_owned());
    let (before_path, after_path) = if log_full_paths {
        (source.map(str::to_string), target.map(str::to_string))
    } else {
        (None, None)
    };
    OperationLogRecord {
        id: new_ulid("oplog"),
        ts: ts.to_string(),
        task_id: task_id.to_string(),
        plan_id: plan_id.to_string(),
        entry_id,
        op_kind: op_kind.to_string(),
        phase: phase.to_string(),
        status: status.to_string(),
        code,
        dir_name,
        old_name,
        new_name,
        before_path,
        after_path,
        overall_completed,
        detail,
    }
}

/// 任务收尾时的审计落库（ADR-0013：单事务批量写；失败降级 stderr 不阻断）。
fn log_apply_oplog(
    inner: &Arc<Inner>,
    task_id: &str,
    plan: &PlanDocument,
    result: &JobResult,
    forward: &HashMap<String, (String, String)>,
) {
    let log_full_paths = (inner.log_full_paths)();
    let overall = result.state == TaskState::Completed;
    let now = now_rfc3339();
    let started = task_started_at(inner, task_id).unwrap_or_else(|| now.clone());
    let mut records = vec![oplog_record(
        task_id,
        &plan.plan_id,
        None,
        &plan.kind,
        "start",
        "ok",
        None,
        None,
        None,
        overall,
        None,
        &started,
        log_full_paths,
    )];
    for entry in &result.report.entries {
        let (source, target) = forward
            .get(&entry.entry_id)
            .map(|(from, to)| (Some(from.as_str()), Some(to.as_str())))
            .unwrap_or((None, None));
        records.push(oplog_record(
            task_id,
            &plan.plan_id,
            Some(entry.entry_id.clone()),
            &plan.kind,
            "entry",
            entry.status.as_str(),
            entry.error.as_ref().map(|error| error.code.clone()),
            source,
            target,
            overall,
            None,
            &now,
            log_full_paths,
        ));
    }
    records.push(oplog_record(
        task_id,
        &plan.plan_id,
        None,
        &plan.kind,
        "finish",
        if overall { "ok" } else { "failed" },
        None,
        None,
        None,
        overall,
        Some(format!("overall state: {}", task_state_str(result.state))),
        &now,
        log_full_paths,
    ));
    inner.write_oplog(records);
}

/// 撤销审计：phase=rollback，成功恢复记 `reverted`（设计 01 §4.3 撤销报告注）。
fn log_undo_oplog(
    inner: &Arc<Inner>,
    task_id: &str,
    plan_id: &str,
    result: &JobResult,
    forward: &HashMap<String, (String, String)>,
) {
    let log_full_paths = (inner.log_full_paths)();
    let overall = result.state == TaskState::Completed;
    let now = now_rfc3339();
    let started = task_started_at(inner, task_id).unwrap_or_else(|| now.clone());
    let kind = journal_plan_kind(&inner.paths, plan_id);
    let mut records = vec![oplog_record(
        task_id,
        plan_id,
        None,
        &kind,
        "start",
        "ok",
        None,
        None,
        None,
        overall,
        None,
        &started,
        log_full_paths,
    )];
    for entry in &result.report.entries {
        let status = match entry.status {
            ApplyStatus::Ok => "reverted",
            other => other.as_str(),
        };
        let (source, target) = forward
            .get(&entry.entry_id)
            .map(|(from, to)| (Some(from.as_str()), Some(to.as_str())))
            .unwrap_or((None, None));
        records.push(oplog_record(
            task_id,
            plan_id,
            Some(entry.entry_id.clone()),
            &kind,
            "rollback",
            status,
            entry.error.as_ref().map(|error| error.code.clone()),
            source,
            target,
            overall,
            None,
            &now,
            log_full_paths,
        ));
    }
    records.push(oplog_record(
        task_id,
        plan_id,
        None,
        &kind,
        "finish",
        if overall { "ok" } else { "failed" },
        None,
        None,
        None,
        overall,
        Some(format!("overall state: {}", task_state_str(result.state))),
        &now,
        log_full_paths,
    ));
    inner.write_oplog(records);
}

/// 编排级失败（如 Journal 不可写）：只落批次 start/finish 与错误码。
fn log_failed_oplog(inner: &Arc<Inner>, task_id: &str, plan_id: &str, result: &JobResult) {
    let log_full_paths = (inner.log_full_paths)();
    let now = now_rfc3339();
    let kind = journal_plan_kind(&inner.paths, plan_id);
    let code = result
        .report
        .entries
        .iter()
        .find_map(|entry| entry.error.as_ref().map(|error| error.code.clone()));
    let records = vec![
        oplog_record(
            task_id,
            plan_id,
            None,
            &kind,
            "start",
            "ok",
            None,
            None,
            None,
            false,
            None,
            &now,
            log_full_paths,
        ),
        oplog_record(
            task_id,
            plan_id,
            None,
            &kind,
            "finish",
            "failed",
            code,
            None,
            None,
            false,
            result.message.clone(),
            &now,
            log_full_paths,
        ),
    ];
    inner.write_oplog(records);
}

fn load_queue(path: &Path) -> PersistedQueue {
    if !path.exists() {
        return PersistedQueue::default();
    }
    match std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|contents| {
            serde_json::from_str::<PersistedQueue>(&contents).map_err(|error| error.to_string())
        }) {
        Ok(queue) => queue,
        Err(error) => {
            let backup =
                path.with_extension(format!("corrupt.{}.json", now_rfc3339().replace(':', "-")));
            let _ = std::fs::rename(path, &backup);
            eprintln!(
                "E9001: task queue snapshot was corrupt ({error}); backed up to {}",
                backup.display()
            );
            PersistedQueue::default()
        }
    }
}

fn write_queue(path: &Path, queue: &PersistedQueue) -> Result<(), KernelError> {
    let json = serde_json::to_string(queue).map_err(|error| {
        KernelError::internal("task queue snapshot is not serializable", error.to_string())
    })?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|error| {
                KernelError::internal(
                    "task queue directory is not writable",
                    format!("{}: {error}", parent.display()),
                )
            })?;
        }
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temp, json).map_err(|error| {
        KernelError::internal(
            "task queue temp file is not writable",
            format!("{}: {error}", temp.display()),
        )
    })?;
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(path).map_err(|error| {
            KernelError::internal(
                "task queue snapshot is not replaceable",
                format!("{}: {error}", path.display()),
            )
        })?;
    }
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        KernelError::internal(
            "task queue snapshot is not writable",
            format!("{}: {error}", path.display()),
        )
    })
}

fn journal_plan_kind(paths: &TaskPaths, plan_id: &str) -> String {
    FileJournal::open(paths.journal_path.clone())
        .and_then(|journal| journal.entries_for_plan(plan_id))
        .ok()
        .and_then(|entries| entries.into_iter().find_map(|entry| entry.plan_kind))
        .unwrap_or_else(|| "c09".to_string())
}

fn applied_entry_ids(paths: &TaskPaths, plan_id: &str) -> Result<BTreeSet<String>, KernelError> {
    let journal = FileJournal::open(paths.journal_path.clone())?;
    Ok(journal
        .entries_for_plan(plan_id)?
        .into_iter()
        .filter(|entry| entry.status == kernel::journal::JournalStatus::Applied)
        .map(|entry| entry.entry_id)
        .collect())
}

fn applied_entry_count(paths: &TaskPaths, plan_id: &str) -> Option<u64> {
    applied_entry_ids(paths, plan_id)
        .ok()
        .map(|ids| ids.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernel::journal::{FsOp, JournalSink};
    use kernel::plan::{PlanEntry, PlanParamValue, PlanStats};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            // Windows 的时钟分辨率较粗，并行测试可能取到同一时间戳；进程内序号 + PID
            // 保证路径唯一（同 config_store 修复）。
            static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            // 不落在 `std::env::temp_dir()`：S01 预检按**目标卷**的可用空间与
            // 200 MiB 余量下限判定，宿主 /tmp 若是小容量 tmpfs（常见 10 MB）会让
            // 「应当放行」的用例误红——那是测试环境事实，不是产品行为。
            // 统一落在 crate 的 target/ 下，与构建产物同卷。
            let base = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("test-tmp");
            fs::create_dir_all(&base).unwrap();
            let path = base.join(format!(
                "batchdesk-tasks-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn plan_for(plan_id: &str, files: &[PathBuf]) -> PlanDocument {
        let mut params = BTreeMap::new();
        params.insert(
            "mode".to_string(),
            PlanParamValue::String("full".to_string()),
        );
        let entries = files
            .iter()
            .enumerate()
            .map(|(index, path)| PlanEntry {
                entry_id: format!("{plan_id}-e{}", index + 1),
                source: path.to_string_lossy().into_owned(),
                target: None,
                action: kernel::plan::PlanAction::Delete,
                relation: None,
                reason: "test duplicate".to_string(),
                conflict: None,
                resolution: None,
                blocked: None,
                expected: None,
                range: None,
                merge: None,
                csv: None,
                csv_merge: None,
                csv_extract: None,
                csv_rows: None,
                csv_dedup: None,
                csv_filter: None,
                csv_columns: None,
                csv_sort: None,
            })
            .collect();
        PlanDocument {
            plan_id: plan_id.to_string(),
            kind: "c09".to_string(),
            params,
            entries,
            stats: PlanStats::default(),
            warnings: Vec::new(),
        }
    }

    /// 终态剪枝落定的有界等待：内存终态先于快照写盘可见，读文件需等待收敛。
    fn wait_snapshot_pruned(queue_path: &std::path::Path) -> PersistedQueue {
        let start = Instant::now();
        loop {
            match fs::read_to_string(queue_path) {
                Ok(contents) => {
                    let persisted: PersistedQueue = serde_json::from_str(&contents).unwrap();
                    if persisted.tasks.is_empty() {
                        return persisted;
                    }
                }
                // 首次落盘可能晚于内存终态：缺文件同样按「尚未收敛」处理。
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("read queue snapshot: {error}"),
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "queue snapshot must be created and pruned of terminal tasks within 5s"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_terminal(queue: &TaskQueue, task_id: &str) -> TaskDetail {
        let start = Instant::now();
        loop {
            if let Some(detail) = queue.get(task_id) {
                if detail.summary.state.is_terminal() {
                    return detail;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "task did not reach a terminal state"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn paths_for(temp: &TempDir) -> TaskPaths {
        TaskPaths {
            quarantine_dir: temp.0.join("quarantine"),
            journal_path: temp.0.join("journal.jsonl"),
            queue_path: temp.0.join("tasks.json"),
            oplog_path: temp.0.join("oplog.sqlite3"),
            diag_log_path: temp.0.join("logs/diagnostic.log"),
        }
    }

    fn test_queue(paths: TaskPaths, emit: EventEmitter) -> TaskQueue {
        test_queue_with_concurrency(paths, emit, Arc::new(|| None))
    }

    fn test_queue_with_concurrency(
        paths: TaskPaths,
        emit: EventEmitter,
        performance_concurrency: Arc<dyn Fn() -> Option<AutoOrNumber> + Send + Sync>,
    ) -> TaskQueue {
        TaskQueue::with_license(
            paths,
            emit,
            Arc::new(kernel::license::AlwaysAllowLicense),
            Arc::new(|| false),
            performance_concurrency,
        )
    }

    /// 带 expected 大小的 c09 计划：预检的磁盘判定要用它算需用空间。
    fn plan_with_sizes(plan_id: &str, files: &[(PathBuf, u64)]) -> PlanDocument {
        let mut params = BTreeMap::new();
        params.insert(
            "mode".to_string(),
            PlanParamValue::String("full".to_string()),
        );
        let entries = files
            .iter()
            .enumerate()
            .map(|(index, (path, size))| PlanEntry {
                entry_id: format!("{plan_id}-e{}", index + 1),
                source: path.to_string_lossy().into_owned(),
                target: None,
                action: kernel::plan::PlanAction::Delete,
                relation: None,
                reason: "test duplicate".to_string(),
                conflict: None,
                resolution: None,
                blocked: None,
                expected: Some(kernel::plan::PlanExpected {
                    size: *size,
                    algorithm: "size".to_string(),
                    hash: None,
                }),
                range: None,
                merge: None,
                csv: None,
                csv_merge: None,
                csv_extract: None,
                csv_rows: None,
                csv_dedup: None,
                csv_filter: None,
                csv_columns: None,
                csv_sort: None,
            })
            .collect();
        PlanDocument {
            plan_id: plan_id.to_string(),
            kind: "c09".to_string(),
            params,
            entries,
            stats: PlanStats::default(),
            warnings: Vec::new(),
        }
    }

    /// 非 c09 的写入型计划（f11 逐级建档）：预检也必须给出磁盘判定（D4）。
    fn f11_plan_with_targets(plan_id: &str, targets: &[PathBuf]) -> PlanDocument {
        let entries = targets
            .iter()
            .enumerate()
            .map(|(index, target)| PlanEntry {
                entry_id: format!("{plan_id}-e{}", index + 1),
                source: String::new(),
                target: Some(target.to_string_lossy().into_owned()),
                action: kernel::plan::PlanAction::CreateDir,
                relation: None,
                reason: "test create directory".to_string(),
                conflict: None,
                resolution: None,
                blocked: None,
                expected: None,
                range: None,
                merge: None,
                csv: None,
                csv_merge: None,
                csv_extract: None,
                csv_rows: None,
                csv_dedup: None,
                csv_filter: None,
                csv_columns: None,
                csv_sort: None,
            })
            .collect();
        PlanDocument {
            plan_id: plan_id.to_string(),
            kind: "f11".to_string(),
            params: BTreeMap::new(),
            entries,
            stats: PlanStats::default(),
            warnings: Vec::new(),
        }
    }

    fn stored(plan: PlanDocument) -> StoredPlan {
        StoredPlan {
            plan,
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            protected_source: ProtectedSource::Params,
        }
    }

    /// 远超任何真实磁盘的安全余量下限（方案 §9.1 判定式里的可配置常数），
    /// 用来确定性地逼出"余量不足"，不依赖测试机的实际空闲空间。
    const UNREACHABLE_MARGIN_FLOOR: u64 = 1 << 60;

    #[test]
    fn preflight_gate_blocks_dispatch_with_e2004_when_disk_margin_is_exceeded() {
        // TC-S01-PRE-03（命中阻断，E2004）：预检结论为整任务阻断时，派发前就返回 E2004。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&quarantine).unwrap();
        let first = root.join("a.txt");
        fs::write(&first, b"same").unwrap();
        let plan_id = new_ulid("preflight-plan");
        let stored = stored(plan_with_sizes(
            &plan_id,
            &[(first.clone(), 4), (root.join("b.txt"), 4)],
        ));

        let blocked = crate::preflight_gate(
            &stored,
            &quarantine,
            UNREACHABLE_MARGIN_FLOOR,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检本身不应失败");
        assert!(blocked.is_task_blocked(), "余量不足必须整任务阻断");
        let error = crate::apply_gate_block(&blocked).expect("阻断时必须给出 E2004");
        assert_eq!(error.code, "E2004");
        assert!(error.retryable, "余量不足属可重试（清理磁盘后重来）");
        let detail = error.detail.unwrap_or_default();
        assert!(
            detail.contains("disk-space"),
            "detail 要带上预检报告供界面逐项显示：{detail}"
        );

        // 对照：同一份计划用缺省余量下限不阻断——证明阻断来自判定式而非夹具坏了。
        let passed = crate::preflight_gate(
            &stored,
            &quarantine,
            platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(!passed.is_task_blocked());
        assert!(crate::apply_gate_block(&passed).is_none());
    }

    #[test]
    fn preflight_gate_checks_disk_for_non_c09_write_plans() {
        // D4：E04 实机里 F11 在剩 1 MiB 的卷上建档 31 条才失败——预检磁盘判定此前
        // 只接 c09，其余写入型计划根本没有 disk-space 项。这里用不可达的余量下限
        // 逼出确定性阻断，不依赖测试机的真实空闲空间。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let target = root.join("created-dir");
        let stored = stored(f11_plan_with_targets(
            &new_ulid("preflight-f11"),
            std::slice::from_ref(&target),
        ));
        let quarantine = temp.0.join("quarantine");

        let blocked = crate::preflight_gate(
            &stored,
            &quarantine,
            UNREACHABLE_MARGIN_FLOOR,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(
            blocked.items.iter().any(|item| item.kind == "disk-space"),
            "f11 等非 c09 写入计划也必须产生 disk-space 判定项（D4）"
        );
        assert!(blocked.is_task_blocked(), "余量不足必须整任务阻断");

        // 对照：把余量下限降到 0 后同一计划应放行（需用空间为 0），证明阻断来自判定式。
        let passed = crate::preflight_gate(
            &stored,
            &quarantine,
            0,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(!passed.is_task_blocked());
    }

    #[test]
    fn disk_requirements_sum_within_a_volume() {
        // D4 的分组细节：同卷需求相加成一次判定（跨卷分组依赖真实多卷，留给实机）。
        let temp = TempDir::new();
        let first = temp.0.join("first");
        let second = temp.0.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        let mut groups = Vec::new();
        crate::add_disk_requirement(&mut groups, &first, 10, 3);
        crate::add_disk_requirement(&mut groups, &second, 20, 0);
        crate::add_disk_requirement(&mut groups, &first, 5, 1);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, first);
        assert_eq!((groups[0].1, groups[0].2), (35, 4));
    }

    #[test]
    fn blocked_preflight_leaves_the_disk_untouched_and_the_plan_stored() {
        // TC-S01-RBK-01（不通过零副作用）：阻断路径上既不写 Journal、也不动隔离目录与源文件。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        let journal = temp.0.join("journal.jsonl");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&quarantine).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let stored = stored(plan_with_sizes(
            &new_ulid("blocked-plan"),
            &[(first.clone(), 4), (second.clone(), 4)],
        ));

        let report = crate::preflight_gate(
            &stored,
            &quarantine,
            UNREACHABLE_MARGIN_FLOOR,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(crate::apply_gate_block(&report).is_some());

        assert!(first.exists() && second.exists(), "源文件必须原地不动");
        assert_eq!(fs::read(&first).unwrap(), b"same");
        assert!(
            fs::read_dir(&quarantine).unwrap().next().is_none(),
            "隔离目录不得出现任何条目"
        );
        assert!(!journal.exists(), "阻断路径不得创建 Journal");
    }

    #[test]
    fn preflight_gate_is_recomputed_every_call_so_a_changed_environment_flips_the_verdict() {
        // TC-S01-PRE-04（环境变化重算）：同一份计划、不重新预览，逐次调用要反映当下事实。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&quarantine).unwrap();
        let first = root.join("a.txt");
        fs::write(&first, b"same").unwrap();
        let stored = stored(plan_with_sizes(
            &new_ulid("recheck-plan"),
            &[(first.clone(), 4)],
        ));
        let gate = |floor: u64| {
            crate::preflight_gate(
                &stored,
                &quarantine,
                floor,
                platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
            )
            .expect("预检采集不应失败")
        };

        let before = gate(platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES);
        assert!(!before.is_task_blocked());
        let tight = gate(UNREACHABLE_MARGIN_FLOOR);
        assert!(
            tight.is_task_blocked(),
            "第二次调用要用上新的余量下限（不得缓存）"
        );
        let after = gate(platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES);
        assert!(
            !after.is_task_blocked(),
            "余量恢复后同一计划重新判定为可执行——报告不是缓存"
        );

        // 文件系统状态变化同样要被下一次调用看见：把源文件设为只读 → 出现 E2002 提示项。
        let mut permissions = fs::metadata(&first).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&first, permissions).unwrap();
        let readonly = gate(platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES);
        let hit = readonly
            .items
            .iter()
            .find(|item| item.kind == "readonly")
            .expect("只读目标要作为环境事实出现在下一次预检报告里");
        assert_eq!(hit.code.as_deref(), Some("E2002"));
        assert!(
            !readonly.is_task_blocked(),
            "只读是条目级提示，不整任务阻断"
        );

        // 还原写位（临时目录随后整体删除，但保持夹具可复用）。Unix 上 set_readonly(false)
        // 会变成全局可写，因此按平台各走各的：POSIX 用精确 mode，Windows 才用该 setter。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&first, fs::Permissions::from_mode(0o644)).unwrap();
        }
        #[cfg(not(unix))]
        {
            let mut writable = fs::metadata(&first).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            writable.set_readonly(false);
            fs::set_permissions(&first, writable).unwrap();
        }
    }

    #[test]
    fn preflight_gate_warns_on_unreachable_unc_without_blocking_the_task() {
        // TC-S01-PRE-05（UNC 不可达降级不阻塞，方案 §4.9）：探测超时/不可达都只降级为提示。
        let temp = TempDir::new();
        let quarantine = temp.0.join("quarantine");
        fs::create_dir_all(&quarantine).unwrap();
        // 用 POSIX 风格 UNC（`//host/share/…`）：两个平台的路径解析都能取到 `\\host\share`
        // 这一根级，`is_network_path` 的两个分支之一就是它（篇 04 §网络路径）。
        let remote = PathBuf::from("//batchdesk.invalid.host/share/a.txt");
        let stored = stored(plan_with_sizes(
            &new_ulid("unc-plan"),
            &[(remote.clone(), 4), (temp.0.join("local.txt"), 4)],
        ));

        let report = crate::preflight_gate(
            &stored,
            &quarantine,
            platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(
            report
                .items
                .iter()
                .any(|item| item.kind == "unc"
                    && item.level != kernel::preflight::PreflightLevel::Pass),
            "网络路径要给出**实际探测过**的 UNC 预检项，而不是\\\"无网络路径\\\"的通过项：{:?}",
            report
                .items
                .iter()
                .map(|item| (item.kind.as_str(), item.level.as_str()))
                .collect::<Vec<_>>()
        );
        assert!(
            !report.is_task_blocked(),
            "不可达／超时按暂不可达降级，不得整任务阻断"
        );
        assert!(
            report
                .items
                .iter()
                .any(|item| item.code.as_deref() == Some("E2005")),
            "该提示要带 E2005 码位（06 码表）"
        );
    }

    #[test]
    fn preflight_passing_plan_then_applies_through_the_queue_and_quarantines_files() {
        // TC-S01-EXE-01（预检通过→执行）：闸放行 → 入队 → 真跑完 → 重复文件进隔离目录。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&quarantine).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let stored = stored(plan_with_sizes(
            &new_ulid("pass-then-apply"),
            &[(first.clone(), 4), (second.clone(), 4)],
        ));

        let report = crate::preflight_gate(
            &stored,
            &quarantine,
            platform::preflight::DEFAULT_DISK_MARGIN_FLOOR_BYTES,
            platform::preflight::DEFAULT_DISK_MARGIN_RATIO,
        )
        .expect("预检采集不应失败");
        assert!(
            crate::apply_gate_block(&report).is_none(),
            "预检必须放行，否则下面的入队不代表真实链路"
        );

        let queue = test_queue(
            TaskPaths {
                quarantine_dir: quarantine.clone(),
                journal_path: temp.0.join("journal.jsonl"),
                queue_path: temp.0.join("tasks.json"),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let apply_id = queue.enqueue_apply(stored, ApplyOptions::default(), None);
        let applied = wait_terminal(&queue, &apply_id);
        assert_eq!(applied.summary.state, TaskState::Completed);
        assert!(
            !first.exists() && !second.exists(),
            "预检放行的计划要真的执行完"
        );
        assert_eq!(fs::read_dir(&quarantine).unwrap().count(), 2);
    }

    /// ADR-0074 的核心承诺：密码只在内存里走一趟，**不进任务快照**。
    ///
    /// 桌面路径上密码从 `planOperation` 的参数进 `AppState.plan_secrets`，`applyPlan`
    /// 取走后随 `Job` 进执行线程；`StoredJob`／`PersistedQueue` 全程不含它。这条用例
    /// 走完整条队列（执行成功、文件真的解出来），再回头检查落盘的快照文件里没有密码。
    #[test]
    fn the_archive_password_never_reaches_the_task_snapshot() {
        use kernel::archive::ArchiveService;
        let dir = TempDir::new();
        let out = dir.0.join("out");
        fs::create_dir_all(&out).unwrap();
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/archive/password/zipcrypto.zip");
        let service = platform::archive::ZipArchiveService;
        let inspect = service
            .inspect(fixture.to_str().unwrap())
            .expect("inspect password fixture");
        let plan = kernel::archive::plan_c10(kernel::archive::PlanC10Input {
            plan_id: new_ulid("c10-password"),
            archive: fixture.to_string_lossy().into_owned(),
            archive_size: inspect.archive_size,
            entries: inspect.entries,
            output_dir: out.to_string_lossy().into_owned(),
            max_total_bytes: 10_000,
            max_ratio: 100.0,
            existing_targets: Vec::new(),
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            name_rules: platform::fs::name_rules(),
            password_provided: true,
        })
        .expect("plan encrypted archive");
        let plan_for_snapshot = plan.clone();
        let queue_path = dir.0.join("tasks.json");
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: dir.0.join("quarantine"),
                journal_path: dir.0.join("journal.jsonl"),
                queue_path: queue_path.clone(),
                oplog_path: dir.0.join("oplog.sqlite3"),
                diag_log_path: dir.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            Some("secret123".to_string()),
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"hello zip\n");

        // 落盘的那一层（`PersistedTask`）根本没有密码的位置：`secret` 只活在
        // 运行期的 `Job` 里。这里直接序列化一次快照 DTO，把"结构上没有这个字段"
        // 钉成断言——比"跑完再看文件里有没有"可靠（终止态任务会从快照里剪掉，
        // 那种断言会退化成永真）。
        let persisted = PersistedTask {
            summary: done.summary.clone(),
            job: StoredJob::Apply {
                plan: stored(plan_for_snapshot),
                options: ApplyOptions::default(),
            },
            entries: Vec::new(),
        };
        let json = serde_json::to_string(&persisted).expect("serialize snapshot");
        assert!(
            !json.contains("\"secret\""),
            "任务快照 DTO 不该有 secret 字段：{json}"
        );
    }

    /// ADR-0074 §5.1：崩溃恢复与重试都拿不到密码——秘密只活在内存，`retry` 插
    /// `secret=None`。加密包任务一旦没有秘密，前置门必须**整单 E3008**，
    /// 而不是逐条失败或"解一半"。
    #[test]
    fn encrypted_archive_without_a_secret_fails_the_whole_task_with_e3008() {
        use kernel::archive::ArchiveService;
        let dir = TempDir::new();
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/archive/password/zipcrypto.zip");
        let service = platform::archive::ZipArchiveService;
        let inspect = service
            .inspect(fixture.to_str().unwrap())
            .expect("inspect password fixture");
        let archive = fixture.to_string_lossy().into_owned();
        let build = |output_dir: &Path| {
            kernel::archive::plan_c10(kernel::archive::PlanC10Input {
                plan_id: new_ulid("c10-password"),
                archive: archive.clone(),
                archive_size: inspect.archive_size,
                entries: inspect.entries.clone(),
                output_dir: output_dir.to_string_lossy().into_owned(),
                max_total_bytes: 10_000,
                max_ratio: 100.0,
                existing_targets: Vec::new(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                name_rules: platform::fs::name_rules(),
                password_provided: true,
            })
            .expect("plan encrypted archive")
        };
        let queue = test_queue(paths_for(&dir), Arc::new(|_, _| {}));

        // ① 计划说要密码、执行期却没给 → 前置门整单 E3008，不进条目循环、不写任何产物。
        let out = dir.0.join("out");
        fs::create_dir_all(&out).unwrap();
        let no_secret = queue.enqueue_apply(stored(build(&out)), ApplyOptions::default(), None);
        let failed = wait_terminal(&queue, &no_secret);
        assert_eq!(
            failed.summary.state,
            TaskState::Failed,
            "缺秘密应整单失败，不是 partial-failed"
        );
        let message = failed.summary.message.clone().unwrap_or_default();
        assert!(
            message.starts_with("E3008"),
            "缺秘密应报 E3008，实际 {message}"
        );
        assert!(
            failed.entries.is_empty(),
            "前置门在条目循环之前，报告里不该有条目明细"
        );
        assert_eq!(
            fs::read_dir(&out).unwrap().count(),
            0,
            "前置门不得写出任何文件（含空目录）"
        );

        // ② 重试同一条失败任务：秘密不会被复活，仍是 E3008。
        let retried_id = queue.retry(&no_secret, None).expect("失败任务应可重试");
        let retried = wait_terminal(&queue, &retried_id);
        assert_eq!(retried.summary.state, TaskState::Failed);
        let retried_message = retried.summary.message.clone().unwrap_or_default();
        assert!(
            retried_message.starts_with("E3008"),
            "重试拿不到秘密应仍报 E3008，实际 {retried_message}"
        );
        assert_eq!(
            fs::read_dir(&out).unwrap().count(),
            0,
            "重试也不得写出任何文件"
        );

        // ③ 对照：给对密码就真能解开——证明上面的失败确实是"缺秘密"而非包坏了。
        let out_ok = dir.0.join("out-ok");
        fs::create_dir_all(&out_ok).unwrap();
        let ok_id = queue.enqueue_apply(
            stored(build(&out_ok)),
            ApplyOptions::default(),
            Some("secret123".to_string()),
        );
        let ok = wait_terminal(&queue, &ok_id);
        assert_eq!(ok.summary.state, TaskState::Completed, "对密码应解开");
        assert_eq!(fs::read(out_ok.join("a.txt")).unwrap(), b"hello zip\n");
    }

    fn write_snapshot(paths: &TaskPaths, task_id: &str, plan: &PlanDocument, state: TaskState) {
        let summary = TaskSummary {
            task_id: task_id.to_string(),
            kind: plan.kind.clone(),
            job: TaskJob::Apply,
            state,
            phase: ProgressPhase::Queued,
            done: 0,
            total: plan.entries.len() as u64,
            plan_id: Some(plan.plan_id.clone()),
            started_at: Some(now_rfc3339()),
            finished_at: None,
            message: None,
            entry_done: None,
            entry_total: None,
        };
        let queue = PersistedQueue {
            tasks: vec![PersistedTask {
                summary,
                job: StoredJob::Apply {
                    plan: StoredPlan {
                        plan: plan.clone(),
                        protected_dirs: Vec::new(),
                        case_sense: CaseSense::Sensitive,
                        protected_source: ProtectedSource::Params,
                    },
                    options: ApplyOptions::default(),
                },
                entries: Vec::new(),
            }],
        };
        write_queue(&paths.queue_path, &queue).unwrap();
    }

    #[test]
    fn apply_and_undo_run_through_the_queue_with_events() {
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        let journal = temp.0.join("journal.jsonl");
        let queue_path = temp.0.join("tasks.json");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let plan = plan_for(&new_ulid("test-plan"), &[first.clone(), second.clone()]);
        let plan_id = plan.plan_id.clone();

        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: quarantine.clone(),
                journal_path: journal.clone(),
                queue_path: queue_path.clone(),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(move |event, payload| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );

        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let applied = wait_terminal(&queue, &apply_id);
        assert_eq!(applied.summary.state, TaskState::Completed);
        assert_eq!(applied.entries.len(), 2);
        assert!(!first.exists());
        assert!(!second.exists());
        assert_eq!(fs::read_dir(&quarantine).unwrap().count(), 2);

        let undo_id = queue.enqueue_undo(plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert_eq!(undone.entries.len(), 2);
        assert!(first.exists());
        assert!(second.exists());

        let persisted = wait_snapshot_pruned(&queue_path);
        assert!(persisted.tasks.is_empty());

        // C17a：操作日志落库——批次 start/finish、逐条 entry、undo 记 reverted；
        // logFullPaths 默认关闭时不写完整路径（ADR-0013）。
        let (oplog, _) = SqliteOperationLog::open(queue.inner.paths.oplog_path.clone()).unwrap();
        let records = oplog.entries_for_plan(&plan_id).unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|record| record.phase == "entry" && record.status == "ok")
                .count(),
            2
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.phase == "rollback" && record.status == "reverted")
                .count(),
            2
        );
        assert!(records
            .iter()
            .any(|record| record.phase == "finish" && record.overall_completed));
        assert!(records
            .iter()
            .all(|record| record.before_path.is_none() && record.after_path.is_none()));
        assert!(records
            .iter()
            .filter(|record| record.phase == "entry")
            .all(|record| record.dir_name.is_some()
                && record.old_name.is_some()
                && record.new_name.is_some()));

        let events = events.lock().unwrap();
        assert!(events.iter().any(|(name, _)| name == EVENT_PROGRESS));
        assert!(events.iter().any(|(name, _)| name == EVENT_STATE));
        assert!(events
            .iter()
            .any(|(name, payload)| name == EVENT_DONE && payload.get("summary").is_some()));
        assert!(events
            .iter()
            .any(|(_, payload)| payload.get("state").and_then(Value::as_str) == Some("completed")));
    }

    #[test]
    fn oplog_and_journal_agree_field_by_field_after_apply_and_undo() {
        // C17a 一致性（T §2.2 注 3）：Journal 记「怎么撤」，操作日志记「做了什么」，
        // 两条审计轨必须逐字段对得上——条目集合、逐条状态、计划类别。
        // 缺这条对照，两边可以各自漂移（例如 Journal 记 Reverted 而日志仍写 ok）而无人发现。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        let quarantine = temp.0.join("quarantine");
        let journal = temp.0.join("journal.jsonl");
        let queue_path = temp.0.join("tasks.json");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let plan = plan_for(
            &new_ulid("consistency-plan"),
            &[first.clone(), second.clone()],
        );
        let plan_id = plan.plan_id.clone();

        let queue = test_queue(
            TaskPaths {
                quarantine_dir: quarantine.clone(),
                journal_path: journal.clone(),
                queue_path: queue_path.clone(),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );

        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        assert_eq!(
            wait_terminal(&queue, &apply_id).summary.state,
            TaskState::Completed
        );
        let undo_id = queue.enqueue_undo(plan_id.clone());
        assert_eq!(
            wait_terminal(&queue, &undo_id).summary.state,
            TaskState::Completed
        );

        let journal = FileJournal::open(queue.inner.paths.journal_path.clone()).unwrap();
        let journal_entries = journal.entries_for_plan(&plan_id).unwrap();
        let (oplog, _) = SqliteOperationLog::open(queue.inner.paths.oplog_path.clone()).unwrap();
        let records = oplog.entries_for_plan(&plan_id).unwrap();

        // 条目集合：Journal 的每条 entry_id 都必须出现在操作日志里，反之亦然。
        let mut journal_ids: Vec<&str> = journal_entries
            .iter()
            .map(|e| e.entry_id.as_str())
            .collect();
        journal_ids.sort_unstable();
        let mut logged_ids: Vec<&str> = records
            .iter()
            .filter(|record| record.phase == "entry")
            .map(|record| record.entry_id.as_deref().expect("逐条记录必须带 entry_id"))
            .collect();
        logged_ids.sort_unstable();
        assert_eq!(
            journal_ids, logged_ids,
            "Journal 与操作日志的条目集合不一致"
        );

        // 逐条状态：Journal 的 Reverted ↔ 操作日志 rollback 相的 reverted。
        for entry in &journal_entries {
            assert_eq!(
                entry.status,
                kernel::journal::JournalStatus::Reverted,
                "撤销后 Journal 条目应为 Reverted"
            );
            let rolled_back = records
                .iter()
                .find(|record| {
                    record.phase == "rollback"
                        && record.entry_id.as_deref() == Some(entry.entry_id.as_str())
                })
                .expect("Journal 条目在操作日志里没有对应的 rollback 记录");
            assert_eq!(rolled_back.status, "reverted");
            assert_eq!(rolled_back.code, None, "成功恢复的条目不该带错误码");
        }

        // 计划类别：两边记的是同一个 plan.kind（缺省补 c09 的兜底不得分歧）。
        let journal_kind = journal_entries
            .iter()
            .find_map(|entry| entry.plan_kind.clone())
            .expect("本批 Journal 条目应带 plan_kind");
        let logged_kind = records
            .iter()
            .find(|record| record.phase == "entry")
            .map(|record| record.op_kind.clone())
            .expect("操作日志应含逐条记录");
        assert_eq!(
            journal_kind, logged_kind,
            "Journal 与操作日志的计划类别不一致"
        );

        // 批次骨架：apply 与 rollback 各有一套 start/finish，且两条都整体完成。
        for phase in ["start", "finish"] {
            assert_eq!(
                records
                    .iter()
                    .filter(|record| record.phase == phase)
                    .count(),
                2,
                "phase={phase} 应各有 apply/rollback 两条"
            );
        }
        assert!(records
            .iter()
            .filter(|record| record.phase == "finish")
            .all(|record| record.overall_completed));
    }

    #[test]
    fn task_state_events_cover_pause_resume_and_queued_cancel() {
        let temp = TempDir::new();
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: temp.0.join("quarantine"),
                journal_path: temp.0.join("journal.jsonl"),
                queue_path: temp.0.join("tasks.json"),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(move |event, payload| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );

        let paused_id = new_ulid("control-pause");
        insert_control_task(&queue, &paused_id);
        queue.pause(&paused_id);
        assert_eq!(
            queue.get(&paused_id).unwrap().summary.state,
            TaskState::Paused
        );
        queue.resume(&paused_id);
        assert_eq!(
            queue.get(&paused_id).unwrap().summary.state,
            TaskState::Running
        );
        queue.cancel(&paused_id);
        assert_eq!(
            queue.get(&paused_id).unwrap().summary.state,
            TaskState::Cancelling
        );

        let queued_id = new_ulid("control-cancel");
        insert_control_task(&queue, &queued_id);
        queue.cancel(&queued_id);
        let cancelled = queue.get(&queued_id).unwrap();
        assert_eq!(cancelled.summary.state, TaskState::Cancelled);
        assert!(cancelled.summary.finished_at.is_some());

        let events = events.lock().unwrap();
        assert!(events.iter().any(|(name, payload)| name == EVENT_STATE
            && payload.get("state").and_then(Value::as_str) == Some("cancelling")));
        assert!(events.iter().any(|(name, payload)| name == EVENT_STATE
            && payload.get("state").and_then(Value::as_str) == Some("cancelled")));
        assert!(events.iter().any(|(name, _)| name == EVENT_DONE));
    }

    #[test]
    fn queued_tasks_preview_in_reverse_insertion_order_with_entry_totals() {
        // C15-PRE-01：两条任务同时在队列时的预览与排序。
        // `insert` 只入队不自动执行，所以排队态可被稳定断言（不会被执行线程抢跑）。
        let temp = TempDir::new();
        let queue = test_queue(paths_for(&temp), Arc::new(|_, _| {}));

        let first_files: Vec<PathBuf> = (0..2)
            .map(|index| temp.0.join(format!("a{index}.txt")))
            .collect();
        let second_files: Vec<PathBuf> = (0..5)
            .map(|index| temp.0.join(format!("b{index}.txt")))
            .collect();
        let first_id = queue.enqueue_apply(
            stored(plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &first_files)),
            ApplyOptions::default(),
            None,
        );
        let second_id = queue.enqueue_apply(
            stored(plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8QA", &second_files)),
            ApplyOptions::default(),
            None,
        );

        // 排序：最新入队的排在最前（`list` 取 order 的倒序）。
        let page = queue.list(0, 10);
        assert_eq!(page.total, 2, "队列里应有两条任务");
        let ids: Vec<&str> = page
            .items
            .iter()
            .map(|item| item.task_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![second_id.as_str(), first_id.as_str()],
            "队列预览应按入队倒序（最新在前）"
        );

        // 分页：total 是全量、items 是当前页。
        let head = queue.list(0, 1);
        assert_eq!(head.total, 2);
        assert_eq!(head.items.len(), 1);
        assert_eq!(head.items[0].task_id, second_id);
        let tail = queue.list(1, 1);
        assert_eq!(tail.total, 2);
        assert_eq!(tail.items[0].task_id, first_id);
        let beyond = queue.list(2, 1);
        assert!(beyond.items.is_empty(), "越界页应为空");

        // 每条任务的预览字段：排队态 + 条目总数 = 计划条目数。
        let second = queue.get(&second_id).expect("第二条任务应可见");
        assert_eq!(second.summary.state, TaskState::Queued);
        assert_eq!(second.summary.phase, ProgressPhase::Queued);
        assert_eq!(second.summary.total, 5, "总数应取计划条目数");
        assert_eq!(second.summary.done, 0, "排队态不得有已完成进度");
        assert!(second.summary.started_at.is_none());
        let first = queue.get(&first_id).expect("第一条任务应可见");
        assert_eq!(first.summary.total, 2);

        // 条目明细在执行期才逐条回填，排队态为空——但计划条目数必须已可见，
        // 否则界面无法在派发前告诉用户"这次要动多少条"。
        assert!(second.entries.is_empty(), "排队态不该有已回填的条目明细");
        assert_eq!(
            queue.get(&second_id).unwrap().summary.plan_id.as_deref(),
            Some("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8QA"),
            "预览应带 planId，供界面在派发前反查计划"
        );
    }

    #[test]
    fn startup_cleans_abandoned_copy_temps_in_quarantine() {
        let temp = TempDir::new();
        let quarantine = temp.0.join("quarantine");
        std::fs::create_dir_all(&quarantine).unwrap();
        // 同 platform 的用例：不能用 u32::MAX——POSIX `kill(pid as pid_t, 0)`
        // 会把它转成 -1（"所有进程"）判为存活，Linux CI 上清理不会发生。
        let dead = quarantine.join(".batchdesk-copy-999999-1");
        std::fs::write(&dead, b"partial").unwrap();
        let _queue = test_queue(paths_for(&temp), Arc::new(|_event, _payload| {}));
        assert!(!dead.exists(), "启动必须清理上一进程崩溃留下的复制临时文件");
    }

    /// ADR-0093：致命错误自动暂停的文案必须**按错误码分岔**且都可操作——
    /// 磁盘满让用户去清理空间，网络断让用户去恢复网络。两者都不能只说"失败了"。
    #[test]
    fn fatal_pause_message_is_actionable_per_error_code() {
        let disk_full = KernelError::new("E2004", "write failed: no space left", None, true);
        let message = super::fatal_pause_message(&disk_full);
        assert!(
            message.contains("磁盘空间不足"),
            "磁盘满必须点名磁盘：{message}"
        );
        assert!(
            message.contains("清理空间后点继续"),
            "磁盘满必须给出可操作的下一步：{message}"
        );
        assert!(
            message.contains("no space left"),
            "必须带上底层原因，便于用户判断是哪块盘：{message}"
        );

        let network = KernelError::new("E2005", "network path disconnected", None, true);
        let message = super::fatal_pause_message(&network);
        assert!(
            message.contains("网络路径"),
            "网络断必须点名网络：{message}"
        );
        assert!(
            message.contains("恢复网络后点继续"),
            "网络断必须给出可操作的下一步：{message}"
        );
    }

    #[test]
    fn auto_pause_sets_reason_and_resume_clears_it() {
        let temp = TempDir::new();
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            paths_for(&temp),
            Arc::new(move |event: &str, payload: Value| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );
        let task_id = new_ulid("auto-pause");
        insert_control_task(&queue, &task_id);
        queue
            .inner
            .auto_pause(&task_id, "网络路径在 3 次退避重试后仍不可达；已暂停");
        let paused = queue.get(&task_id).unwrap();
        assert_eq!(paused.summary.state, TaskState::Paused);
        assert!(
            paused
                .summary
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("网络路径"),
            "自动暂停必须带可操作原因：{:?}",
            paused.summary.message
        );
        {
            let captured = events.lock().unwrap();
            assert!(
                captured.iter().any(|(name, payload)| {
                    name == EVENT_STATE
                        && payload.get("state").and_then(Value::as_str) == Some("paused")
                        && payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .contains("网络路径")
                }),
                "暂停状态事件必须携带原因（实机曾只发 state，界面看不到原因）：{captured:?}"
            );
        }
        queue.resume(&task_id);
        let resumed = queue.get(&task_id).unwrap();
        assert_eq!(resumed.summary.state, TaskState::Running);
        assert!(resumed.summary.message.is_none(), "恢复后不得留旧暂停原因");
        {
            let captured = events.lock().unwrap();
            assert!(
                captured.iter().any(|(name, payload)| {
                    name == EVENT_STATE
                        && payload.get("state").and_then(Value::as_str) == Some("running")
                        && payload.get("message").is_some_and(Value::is_null)
                }),
                "恢复状态事件必须清空旧原因：{captured:?}"
            );
        }
    }

    #[test]
    fn diag_log_records_lifecycle_events_with_task_id() {
        let temp = TempDir::new();
        let queue = test_queue(paths_for(&temp), Arc::new(|_event, _payload| {}));
        let task_id = new_ulid("diag-lifecycle");
        insert_control_task(&queue, &task_id);
        queue.inner.mark_started(&task_id, false);
        queue
            .inner
            .auto_pause(&task_id, "网络路径在 3 次退避重试后仍不可达；已暂停");
        queue.inner.finish(
            &task_id,
            TaskState::Cancelled,
            ApplyReport {
                plan_id: new_ulid("diag-plan"),
                task_id: task_id.clone(),
                entries: Vec::new(),
                undone_by: None,
            },
            Some("cancelled while paused".to_string()),
        );
        let records = queue.inner.diag.read_recent(20);
        let messages: Vec<&str> = records.iter().map(|r| r.message.as_str()).collect();
        assert!(
            messages.contains(&"task started"),
            "启动必须落诊断：{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("网络路径在 3 次退避重试后仍不可达")),
            "自动暂停原因必须落诊断：{messages:?}"
        );
        assert!(
            messages.contains(&"cancelled while paused"),
            "终态必须落诊断：{messages:?}"
        );
        for record in &records {
            assert_eq!(record.target, "task-queue");
            assert_eq!(record.task_id.as_deref(), Some(task_id.as_str()));
            assert!(
                !record.ts.is_empty() && record.ts.contains('T'),
                "时间戳必须是 RFC 3339：{}",
                record.ts
            );
        }
        let level_of = |expected: &str| {
            records
                .iter()
                .find(|r| r.message == expected)
                .map(|r| r.level.as_str())
                .unwrap_or_default()
        };
        assert_eq!(level_of("task started"), "info");
        assert_eq!(level_of("cancelled while paused"), "info");
        assert_eq!(
            level_of("网络路径在 3 次退避重试后仍不可达；已暂停"),
            "warn",
            "自动暂停是异常路径，级别必须是 warn"
        );
    }

    #[test]
    fn diag_log_records_failed_entry_codes_on_failure() {
        let temp = TempDir::new();
        let queue = test_queue(paths_for(&temp), Arc::new(|_event, _payload| {}));
        let task_id = new_ulid("diag-failed");
        insert_control_task(&queue, &task_id);
        queue.inner.mark_started(&task_id, false);
        let entries: Vec<ApplyEntryReport> = ["E2002", "E2002", "E2008"]
            .iter()
            .enumerate()
            .map(|(index, code)| ApplyEntryReport {
                entry_id: format!("e{index}"),
                status: ApplyStatus::Failed,
                error: Some(KernelError::new(*code, "boom", None, false)),
                detail: None,
            })
            .collect();
        queue.inner.finish(
            &task_id,
            TaskState::Failed,
            ApplyReport {
                plan_id: new_ulid("diag-plan"),
                task_id: task_id.clone(),
                entries,
                undone_by: None,
            },
            Some("3 entries failed".to_string()),
        );
        let records = queue.inner.diag.read_recent(20);
        let failure = records
            .iter()
            .find(|record| record.message == "3 entries failed")
            .expect("失败终态必须落诊断");
        assert_eq!(
            failure.code.as_deref(),
            Some("E2002"),
            "首个失败条目的码要进诊断轨，支持包的错误码统计靠它"
        );
        let fields = failure.fields.as_ref().expect("失败终态必须带计数字段");
        assert_eq!(fields["failed"], json!(3));
        assert_eq!(fields["total"], json!(3));
        assert_eq!(fields["failedCode"], json!("E2002"));
    }

    #[test]
    fn restart_marks_unfinished_tasks_interrupted_and_resume_skips_applied_entries() {
        let temp = TempDir::new();
        let paths = paths_for(&temp);
        fs::create_dir_all(&paths.quarantine_dir).unwrap();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let plan = plan_for(&new_ulid("recover-plan"), &[first.clone(), second.clone()]);
        let plan_id = plan.plan_id.clone();
        let task_id = new_ulid("recover-task");

        let quarantined = paths.quarantine_dir.join("a.txt");
        fs::rename(&first, &quarantined).unwrap();
        let mut journal = FileJournal::open(paths.journal_path.clone()).unwrap();
        journal
            .append_with_kind(
                &plan_id,
                &plan.entries[0].entry_id,
                &now_rfc3339(),
                "c09",
                FsOp::Quarantine {
                    from: first.to_string_lossy().into_owned(),
                    to: quarantined.to_string_lossy().into_owned(),
                },
                FsOp::Rename {
                    from: quarantined.to_string_lossy().into_owned(),
                    to: first.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        write_snapshot(&paths, &task_id, &plan, TaskState::Running);

        let queue = test_queue(paths, Arc::new(|_, _| {}));
        let detail = queue.get(&task_id).unwrap();
        assert_eq!(detail.summary.state, TaskState::Interrupted);
        assert!(detail.summary.finished_at.is_none());

        let resumed = queue.recover(&task_id, RecoveryAction::Resume).unwrap();
        assert_eq!(resumed, task_id);
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert_eq!(done.entries.len(), 1, "only the unfinished entry runs");
        assert!(!second.exists());
        assert!(!first.exists());
        let journal = FileJournal::open(queue.inner.paths.journal_path.clone()).unwrap();
        assert_eq!(journal.entries_for_plan(&plan_id).unwrap().len(), 2);
    }

    #[test]
    fn recover_rollback_restores_applied_entries_and_cancels_the_original_task() {
        let temp = TempDir::new();
        let paths = paths_for(&temp);
        fs::create_dir_all(&paths.quarantine_dir).unwrap();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        fs::write(&first, b"same").unwrap();
        let plan = plan_for(&new_ulid("rollback-plan"), std::slice::from_ref(&first));
        let plan_id = plan.plan_id.clone();
        let task_id = new_ulid("rollback-task");

        let quarantined = paths.quarantine_dir.join("a.txt");
        fs::rename(&first, &quarantined).unwrap();
        let mut journal = FileJournal::open(paths.journal_path.clone()).unwrap();
        journal
            .append_with_kind(
                &plan_id,
                &plan.entries[0].entry_id,
                &now_rfc3339(),
                "c09",
                FsOp::Quarantine {
                    from: first.to_string_lossy().into_owned(),
                    to: quarantined.to_string_lossy().into_owned(),
                },
                FsOp::Rename {
                    from: quarantined.to_string_lossy().into_owned(),
                    to: first.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        write_snapshot(&paths, &task_id, &plan, TaskState::Running);

        let queue = test_queue(paths, Arc::new(|_, _| {}));
        assert_eq!(
            queue.get(&task_id).unwrap().summary.state,
            TaskState::Interrupted
        );
        let undo_id = queue.recover(&task_id, RecoveryAction::Rollback).unwrap();
        assert_ne!(undo_id, task_id);
        assert_eq!(
            queue.get(&task_id).unwrap().summary.state,
            TaskState::Cancelled
        );
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert!(first.exists());
        let journal = FileJournal::open(queue.inner.paths.journal_path.clone()).unwrap();
        assert_eq!(
            journal.entries_for_plan(&plan_id).unwrap()[0].status,
            kernel::journal::JournalStatus::Reverted
        );
    }

    #[test]
    fn recover_discard_keeps_applied_state_and_cancels_the_task() {
        let temp = TempDir::new();
        let paths = paths_for(&temp);
        fs::create_dir_all(&paths.quarantine_dir).unwrap();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        fs::write(&first, b"same").unwrap();
        let plan = plan_for(&new_ulid("discard-plan"), std::slice::from_ref(&first));
        let plan_id = plan.plan_id.clone();
        let task_id = new_ulid("discard-task");

        let quarantined = paths.quarantine_dir.join("a.txt");
        fs::rename(&first, &quarantined).unwrap();
        let mut journal = FileJournal::open(paths.journal_path.clone()).unwrap();
        journal
            .append_with_kind(
                &plan_id,
                &plan.entries[0].entry_id,
                &now_rfc3339(),
                "c09",
                FsOp::Quarantine {
                    from: first.to_string_lossy().into_owned(),
                    to: quarantined.to_string_lossy().into_owned(),
                },
                FsOp::Rename {
                    from: quarantined.to_string_lossy().into_owned(),
                    to: first.to_string_lossy().into_owned(),
                },
            )
            .unwrap();
        write_snapshot(&paths, &task_id, &plan, TaskState::Running);

        let queue = test_queue(paths, Arc::new(|_, _| {}));
        let discarded = queue.recover(&task_id, RecoveryAction::Discard).unwrap();
        assert_eq!(discarded, task_id);
        assert_eq!(
            queue.get(&task_id).unwrap().summary.state,
            TaskState::Cancelled
        );
        assert!(
            quarantined.exists(),
            "discard leaves applied state untouched"
        );
        assert!(!first.exists());
        let persisted: PersistedQueue =
            serde_json::from_str(&fs::read_to_string(&queue.inner.paths.queue_path).unwrap())
                .unwrap();
        assert!(persisted.tasks.is_empty());
    }

    #[test]
    fn corrupt_snapshot_is_backed_up_and_the_queue_starts_empty() {
        let temp = TempDir::new();
        let paths = paths_for(&temp);
        fs::write(&paths.queue_path, b"not json").unwrap();
        let queue = test_queue(paths.clone(), Arc::new(|_, _| {}));
        assert_eq!(queue.list(0, 10).total, 0);
        let backups: Vec<_> = fs::read_dir(&temp.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("tasks.corrupt.")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert!(!paths.queue_path.exists());
    }

    #[test]
    fn retry_reruns_only_failed_entries_under_a_new_task_id() {
        let temp = TempDir::new();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let present = root.join("a.txt");
        let missing = root.join("b.txt");
        fs::write(&present, b"same").unwrap();
        let plan = plan_for(&new_ulid("retry-plan"), &[present.clone(), missing.clone()]);
        let plan_id = plan.plan_id.clone();
        let ok_entry = plan.entries[0].entry_id.clone();
        let failed_entry = plan.entries[1].entry_id.clone();

        let queue = test_queue(paths_for(&temp), Arc::new(|_, _| {}));
        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &apply_id);
        assert_eq!(done.summary.state, TaskState::PartialFailed);

        let error = queue
            .retry(&apply_id, Some(vec![ok_entry.clone()]))
            .unwrap_err();
        assert_eq!(error.code, "E1002", "applied entries are not retryable");

        let retry_id = queue.retry(&apply_id, None).unwrap();
        assert_ne!(retry_id, apply_id);
        let retried = wait_terminal(&queue, &retry_id);
        assert_eq!(retried.summary.state, TaskState::Failed);
        assert_eq!(retried.entries.len(), 1, "only the failed entry reruns");
        assert_eq!(retried.entries[0].entry_id, failed_entry);
        assert_eq!(retried.entries[0].status, ApplyStatus::Failed);
        // 设计 01 §6：新任务引用原 planId，不复活旧任务。
        let retried_plan_id = {
            let state = queue.inner.state.lock().unwrap();
            state.tasks.get(&retry_id).unwrap().plan_id.clone()
        };
        assert_eq!(retried_plan_id, plan_id);
        assert_eq!(
            queue.get(&apply_id).unwrap().summary.state,
            TaskState::PartialFailed,
            "the original task stays terminal"
        );
    }

    #[test]
    fn retry_after_orchestration_failure_requeues_all_entries() {
        let temp = TempDir::new();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let plan = plan_for(&new_ulid("orch-retry-plan"), &[first, second]);
        // Journal 路径指向目录 → apply 打开 Journal 失败，编排级失败（报告零条目）。
        let journal_dir = temp.0.join("journal-dir");
        fs::create_dir_all(&journal_dir).unwrap();
        let paths = TaskPaths {
            quarantine_dir: temp.0.join("quarantine"),
            journal_path: journal_dir,
            queue_path: temp.0.join("tasks.json"),
            oplog_path: temp.0.join("oplog.sqlite3"),
            diag_log_path: temp.0.join("logs/diagnostic.log"),
        };
        fs::create_dir_all(&paths.quarantine_dir).unwrap();
        let queue = test_queue(paths, Arc::new(|_, _| {}));
        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &apply_id);
        assert_eq!(done.summary.state, TaskState::Failed);
        assert!(done.entries.is_empty());

        let retry_id = queue.retry(&apply_id, None).unwrap();
        let retried = wait_terminal(&queue, &retry_id);
        assert_eq!(
            retried.summary.state,
            TaskState::Failed,
            "the journal is still unwritable"
        );
        assert_eq!(
            retried.summary.total, 2,
            "every entry was requeued after an orchestration-level failure"
        );
    }

    /// TC-C15-RBK-02：部分失败重试的「失败 → 重试 → 成功」全链路（可复现的瞬时故障注入）。
    ///
    /// 既有两条重试用例只验**队列簿记**（重跑哪些条目、新 taskId、原任务保持终态），
    /// 且重试仍以失败告终；本条注入的是**环境瞬时故障**（源文件缺失），
    /// 解除后重试必须真的把活干完——这才是「重试」这个动作的产品意义。
    #[test]
    fn retry_succeeds_after_a_transient_environment_failure() {
        let temp = TempDir::new();
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            paths_for(&temp),
            Arc::new(move |event, payload| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );

        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let present = root.join("a.txt");
        let transient = root.join("b.txt");
        fs::write(&present, b"same").unwrap();
        // b.txt 故意缺失：第一次 apply 该条目因 E2001 失败（可复现的失败注入）。
        let plan = plan_for(
            &new_ulid("retry-transient-plan"),
            &[present.clone(), transient.clone()],
        );
        let failed_entry = plan.entries[1].entry_id.clone();

        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &apply_id);
        assert_eq!(done.summary.state, TaskState::PartialFailed);
        assert_eq!(done.entries.len(), 2);
        assert_eq!(done.entries[0].status, ApplyStatus::Ok);
        assert_eq!(done.entries[1].status, ApplyStatus::Failed);
        assert!(!present.exists(), "成功的条目已被删进隔离目录");
        assert!(!transient.exists(), "失败的条目本就不存在");

        // 解除瞬时故障：把缺失的源补回来（这是「重试能成功」的唯一条件）。
        fs::write(&transient, b"same").unwrap();

        let retry_id = queue.retry(&apply_id, None).unwrap();
        assert_ne!(retry_id, apply_id, "重试必须开新任务（设计 01 §6）");
        let retried = wait_terminal(&queue, &retry_id);
        assert_eq!(
            retried.summary.state,
            TaskState::Completed,
            "解除故障后重试应把剩下的活干完"
        );
        assert_eq!(retried.entries.len(), 1, "只重跑失败的那一条");
        assert_eq!(retried.entries[0].entry_id, failed_entry);
        assert_eq!(retried.entries[0].status, ApplyStatus::Ok);
        assert!(!transient.exists(), "重试把补回来的文件也删掉了");
        assert_eq!(
            queue.get(&apply_id).unwrap().summary.state,
            TaskState::PartialFailed,
            "原任务保持终态，不被复活"
        );

        // 事件链：新任务走完整的 queued → executing → progress → done。
        // done 由 worker 在 persist/state **之后**才发出，而 wait_terminal 可能先观察到终态，
        // 所以这里用有界等待而不是抢跑断言（实测约 1/5 概率踩到这个竞态）。
        let event_count = |name: &str| {
            let events = events.lock().unwrap();
            events
                .iter()
                .filter(|(event, payload)| {
                    event == name
                        && payload.get("taskId").and_then(Value::as_str) == Some(retry_id.as_str())
                })
                .count()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while event_count(EVENT_DONE) == 0 {
            assert!(
                Instant::now() < deadline,
                "重试任务未发出 done 事件（重试任务 {retry_id}）"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(event_count(EVENT_DONE), 1, "重试任务应发出一次 done 事件");
        assert!(event_count(EVENT_PROGRESS) >= 1, "重试任务应发出进度事件");
    }

    #[test]
    fn apply_completes_when_operation_log_is_unavailable() {
        let temp = TempDir::new();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("a.txt");
        fs::write(&file, b"same").unwrap();
        // 预置高版本操作日志（E1007）→ 审计轨降级，批处理不受阻（ADR-0013）。
        let oplog_path = temp.0.join("oplog.sqlite3");
        let connection = rusqlite::Connection::open(&oplog_path).unwrap();
        connection
            .execute_batch("PRAGMA user_version = 99")
            .unwrap();
        drop(connection);

        let plan = plan_for(&new_ulid("oplog-degraded"), std::slice::from_ref(&file));
        let queue = test_queue(paths_for(&temp), Arc::new(|_, _| {}));
        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &apply_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert!(!file.exists(), "the batch itself must still run");
        match SqliteOperationLog::open(oplog_path) {
            Err(error) => assert_eq!(error.code, "E1007"),
            Ok(_) => panic!("the degraded operation log stays unusable"),
        }
    }

    #[test]
    fn undo_tasks_report_job_undo_while_kind_stays_the_plan_code() {
        // 判别执行/回滚靠 `job`：`kind` 是被处理计划的功能码，撤销任务也照样是它。
        // 界面曾按 `kind === "undo"` 判别，而壳层从不发出那个值，于是回滚任务
        // 提供「重试失败项」（retryTask 必拒）与二次「撤销」（回滚是终态）。
        let temp = TempDir::new();
        let root = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("a.txt");
        let second = root.join("b.txt");
        fs::write(&first, b"same").unwrap();
        fs::write(&second, b"same").unwrap();
        let plan = plan_for(&new_ulid("job-plan"), &[first.clone(), second.clone()]);
        let plan_id = plan.plan_id.clone();
        let plan_kind = plan.kind.clone();

        // 录事件：`task://done` 的 `kind` 是**任务类别**（apply/undo），不是功能码——
        // 取消后的「是否一并撤销」判别全靠它（设计 01 §4.3）。
        let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: temp.0.join("quarantine"),
                journal_path: temp.0.join("journal.jsonl"),
                queue_path: temp.0.join("tasks.json"),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(move |event: &str, payload: Value| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );

        let apply_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let applied = wait_terminal(&queue, &apply_id);
        assert_eq!(applied.summary.job, TaskJob::Apply);
        assert_eq!(applied.summary.kind, plan_kind);

        let undo_id = queue.enqueue_undo(plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.job, TaskJob::Undo);
        assert_eq!(
            undone.summary.kind, plan_kind,
            "undo tasks carry the reverted plan's code, never the literal \"undo\""
        );

        // 列表与 wire 形状：界面拿到的每条 summary 都带 job（TS 侧按它判别）。
        let page = queue.list(0, 10);
        let by_id: std::collections::HashMap<String, TaskJob> = page
            .items
            .iter()
            .map(|item| (item.task_id.clone(), item.job))
            .collect();
        assert_eq!(by_id.get(&apply_id), Some(&TaskJob::Apply));
        assert_eq!(by_id.get(&undo_id), Some(&TaskJob::Undo));
        let wire = serde_json::to_value(&undone.summary).unwrap();
        assert_eq!(wire["job"], Value::String("undo".to_string()));

        // `finish()` 先把状态置为终态、再 emit state/done；`wait_terminal` 轮询的是
        // 状态，因此可能先看到终态、事件还没到齐。这里等事件收齐再断言——否则
        // 测试自身带时序竞态（实测出现过只录到 1 条 done 的假绿/假红）。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let count = events
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == EVENT_DONE)
                .count();
            if count >= 2 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // `task://done` 的 `kind` 必须是任务类别：界面靠 `kind === "apply"` 决定
        // 要不要问「已完成 N 项，是否一并撤销？」（方案 §7.7）。壳层曾把**功能码**
        // 塞进这个字段（`c09`），条件恒假，询问框成了死代码。
        let done_kinds: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == EVENT_DONE)
            .filter_map(|(_, payload)| payload.get("kind").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        assert_eq!(
            done_kinds,
            vec!["apply".to_string(), "undo".to_string()],
            "done 事件的 kind 是任务类别，不是功能码（实测曾下发 {plan_kind}）"
        );
    }

    #[test]
    fn retry_rejects_undo_jobs_running_tasks_and_unknown_ids() {
        let temp = TempDir::new();
        let queue = test_queue(paths_for(&temp), Arc::new(|_, _| {}));
        let running_id = new_ulid("retry-running");
        insert_control_task(&queue, &running_id);
        assert_eq!(
            queue.retry(&running_id, None).unwrap_err().code,
            "E1002",
            "non-terminal tasks cannot be retried"
        );
        {
            let mut state = queue.inner.state.lock().unwrap();
            let record = state.tasks.get_mut(&running_id).unwrap();
            record.summary.state = TaskState::Failed;
        }
        assert_eq!(
            queue.retry(&running_id, None).unwrap_err().code,
            "E1002",
            "undo jobs cannot be retried"
        );
        assert_eq!(queue.retry("no-such-task", None).unwrap_err().code, "E1001");
    }

    #[test]
    fn progress_bursts_are_coalesced_and_flushed_on_phase_change() {
        let temp = TempDir::new();
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            paths_for(&temp),
            Arc::new(move |event, payload| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );
        let task_id = new_ulid("coalesce");
        insert_control_task(&queue, &task_id);

        for done in 1..=200u64 {
            queue.inner.record_progress(
                &task_id,
                &ProgressEvent {
                    task_id: task_id.clone(),
                    phase: ProgressPhase::Executing,
                    done,
                    total: 200,
                    message: None,
                    entry_done: None,
                    entry_total: None,
                },
            );
        }
        queue.inner.record_progress(
            &task_id,
            &ProgressEvent {
                task_id: task_id.clone(),
                phase: ProgressPhase::Journaling,
                done: 1,
                total: 1,
                message: None,
                entry_done: None,
                entry_total: None,
            },
        );

        let emitted: Vec<Value> = {
            let guard = events.lock().unwrap();
            guard
                .iter()
                .filter(|(name, _)| name == EVENT_PROGRESS)
                .filter(|(_, payload)| {
                    payload.get("taskId").and_then(Value::as_str) == Some(task_id.as_str())
                })
                .map(|(_, payload)| payload.clone())
                .collect()
        };
        assert!(!emitted.is_empty());
        assert!(
            emitted.len() < 200,
            "same-phase progress bursts must be coalesced"
        );
        let phase_of = |payload: &Value| {
            payload
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let executing: Vec<&Value> = emitted
            .iter()
            .filter(|payload| phase_of(payload) == "executing")
            .collect();
        assert_eq!(
            executing
                .last()
                .and_then(|payload| payload.get("done"))
                .and_then(Value::as_u64),
            Some(200),
            "the latest coalesced count is flushed on the phase change"
        );
        assert_eq!(
            phase_of(emitted.last().unwrap()),
            "journaling",
            "phase transitions are pushed immediately"
        );
        assert_eq!(
            queue.get(&task_id).unwrap().summary.done,
            200,
            "TaskSummary keeps updating even when the push is coalesced"
        );
    }

    /// 条目内（字节级）进度（ADR-0100）：条目内事件只更新字节字段、不动条目计数；
    /// 条目边界事件清掉字节进度，避免下一条目张冠李戴。
    #[test]
    fn entry_level_byte_progress_is_recorded_and_cleared_on_boundary() {
        let temp = TempDir::new();
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let sink = Arc::clone(&events);
        let queue = test_queue(
            paths_for(&temp),
            Arc::new(move |event, payload| {
                sink.lock().unwrap().push((event.to_string(), payload));
            }),
        );
        let task_id = new_ulid("entry-progress");
        insert_control_task(&queue, &task_id);

        queue.inner.record_progress(
            &task_id,
            &ProgressEvent {
                task_id: task_id.clone(),
                phase: ProgressPhase::Executing,
                done: 0,
                total: 0,
                message: None,
                entry_done: Some(1024),
                entry_total: Some(4096),
            },
        );
        {
            let summary = queue.get(&task_id).unwrap().summary.clone();
            assert_eq!(summary.entry_done, Some(1024));
            assert_eq!(summary.entry_total, Some(4096));
            assert_eq!(
                summary.done, 0,
                "条目内事件不得改动条目计数（此时仍是本条目进行中）"
            );
        }

        queue.inner.record_progress(
            &task_id,
            &ProgressEvent {
                task_id: task_id.clone(),
                phase: ProgressPhase::Executing,
                done: 1,
                total: 1,
                message: None,
                entry_done: None,
                entry_total: None,
            },
        );
        let summary = queue.get(&task_id).unwrap().summary.clone();
        assert_eq!(summary.entry_done, None, "条目边界事件清掉字节进度");
        assert_eq!(summary.entry_total, None);
        assert_eq!(summary.done, 1);
        assert_eq!(summary.total, 1);

        // 推给界面的负载里确实带过字节字段
        let emitted: Vec<Value> = {
            let guard = events.lock().unwrap();
            guard
                .iter()
                .filter(|(name, _)| name == EVENT_PROGRESS)
                .filter(|(_, payload)| {
                    payload.get("taskId").and_then(Value::as_str) == Some(task_id.as_str())
                })
                .map(|(_, payload)| payload.clone())
                .collect()
        };
        assert!(
            emitted
                .iter()
                .any(|payload| payload.get("entryTotal").and_then(Value::as_u64) == Some(4096)),
            "条目内进度要推到界面"
        );
    }

    #[test]
    fn generic_plan_kinds_execute_through_the_desktop_queue() {
        // UI 接入切片：非 c09 计划（c07 move）经桌面队列走通用执行器。
        let dir = TempDir::new();
        let quarantine = dir.0.join("quarantine");
        let journal_path = dir.0.join("journal.jsonl");
        let queue_path = dir.0.join("tasks.json");
        let root = dir.0.join("tree");
        let dst = dir.0.join("dst");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();

        let entries = vec![kernel::plan::PlanEntry {
            entry_id: "e1".to_string(),
            source: root.join("a.txt").to_string_lossy().into_owned(),
            target: Some(
                dst.join("archived")
                    .join("a.txt")
                    .to_string_lossy()
                    .into_owned(),
            ),
            action: kernel::plan::PlanAction::Move,
            relation: None,
            reason: "c07 manifest move".to_string(),
            conflict: None,
            resolution: None,
            blocked: None,
            expected: None,
            range: None,
            merge: None,
            csv: None,
            csv_merge: None,
            csv_extract: None,
            csv_rows: None,
            csv_dedup: None,
            csv_filter: None,
            csv_columns: None,
            csv_sort: None,
        }];
        let plan = kernel::plan::PlanDocument {
            plan_id: new_ulid("c07-ui"),
            kind: "c07".to_string(),
            params: BTreeMap::new(),
            entries,
            stats: kernel::plan::PlanStats::default(),
            warnings: Vec::new(),
        };
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: quarantine,
                journal_path,
                queue_path,
                oplog_path: dir.0.join("oplog.sqlite3"),
                diag_log_path: dir.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan: plan.clone(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert!(dst.join("archived/a.txt").exists());
        assert!(!root.join("a.txt").exists());
        assert_eq!(done.entries[0].status, kernel::apply::ApplyStatus::Ok);

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert!(root.join("a.txt").exists());
    }

    #[test]
    fn entry_concurrency_follows_the_manual_setting_and_stays_in_contract_range() {
        // 方案 §5.12（手动档 1–16）＋§7.10（运行中调整只影响尚未派发的条目）。
        let fs = CliFsAdapter::new(None);
        // 无盘符的路径问不出介质 → Unknown（保守档），自动档因此是确定值。
        let plan = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Number(4)), 1, &plan, &fs),
            4
        );
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Number(0)), 1, &plan, &fs),
            1,
            "越界下沿夹到 1"
        );
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Number(99)), 1, &plan, &fs),
            16,
            "越界上沿夹到契约上限 16"
        );
    }

    /// 方案 §5.12「并发的默认值（决策）：按介质自适应」的自动档接线。
    /// c09 是 CPU 密集（哈希去重），核数减一、上限 8。
    #[test]
    fn auto_concurrency_is_adaptive_for_cpu_bound_plans() {
        let fs = CliFsAdapter::new(None);
        let plan = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let expected = (cpus - 1).clamp(1, 8);
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Auto), 1, &plan, &fs),
            expected,
            "自动档应取介质自适应值（c09＝CPU 密集＝核数减一，上限 8）"
        );
        assert_eq!(
            resolve_entry_concurrency(None, 1, &plan, &fs),
            expected,
            "未设置同样走自适应"
        );
    }

    /// 方案 §5.12 的队列背压：**超大文件（>2 GB）自动把并发降为 1–2**。
    /// 它是内存背压而不是用户偏好，所以手动档设 8 也一样被压下来。
    #[test]
    fn huge_entries_force_the_concurrency_cap() {
        use kernel::plan::PlanExpected;
        let fs = CliFsAdapter::new(None);

        let mut huge = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        huge.entries[0].expected = Some(PlanExpected {
            size: kernel::apply::HUGE_FILE_ENTRY_BYTES + 1,
            algorithm: "sha256".to_string(),
            hash: None,
        });
        // 无盘符路径 → 介质 Unknown → 上限取 1（方案给的是区间 1–2）
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Auto), 1, &huge, &fs),
            1,
            "超大条目必须把自动档压到 1"
        );
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Number(8)), 1, &huge, &fs),
            1,
            "手动档设 8 也不得绕过超大文件背压"
        );

        // 边界：恰好 2 GiB 不算超大，并发不受影响
        let mut boundary = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        boundary.entries[0].expected = Some(PlanExpected {
            size: kernel::apply::HUGE_FILE_ENTRY_BYTES,
            algorithm: "sha256".to_string(),
            hash: None,
        });
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Auto), 1, &boundary, &fs),
            (cpus - 1).clamp(1, 8),
            "恰好 2 GiB 是「>2 GB」之外的边界，不该触发背压"
        );

        // 条目不带体积信息时按原值，不臆测
        let plain = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        assert!(plain.entries[0].expected.is_none());
    }

    /// 调用方显式要求更高时，自动档尊重其意图（上限 16）。
    #[test]
    fn auto_concurrency_respects_an_explicit_higher_request() {
        let fs = CliFsAdapter::new(None);
        let plan = plan_for("01J9Z3K8Y6Q8Q8Q8Q8Q8Q8Q8Q8", &[PathBuf::from("/virtual/a")]);
        assert_eq!(
            resolve_entry_concurrency(Some(AutoOrNumber::Auto), 12, &plan, &fs),
            12,
            "调用方要求 12 就应给 12，不被自适应压低"
        );
    }

    #[test]
    fn manual_concurrency_from_settings_is_read_once_at_dispatch() {
        // 派发时读取：设置读一次，越界值夹取后任务照常完成。
        // 若把 99 原样透传，kernel 的 validate_apply_limits 会以 E1002 拒单——这条即红。
        let dir = TempDir::new();
        let root = dir.0.join("src");
        let dst = dir.0.join("dst");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("b.txt"), b"b").unwrap();
        let entries = ["a.txt", "b.txt"]
            .iter()
            .enumerate()
            .map(|(index, name)| PlanEntry {
                entry_id: format!("e{}", index + 1),
                source: root.join(name).to_string_lossy().into_owned(),
                target: Some(dst.join(name).to_string_lossy().into_owned()),
                action: kernel::plan::PlanAction::Copy,
                relation: None,
                reason: "c15 concurrency".to_string(),
                conflict: None,
                resolution: None,
                blocked: None,
                expected: None,
                range: None,
                merge: None,
                csv: None,
                csv_merge: None,
                csv_extract: None,
                csv_rows: None,
                csv_dedup: None,
                csv_filter: None,
                csv_columns: None,
                csv_sort: None,
            })
            .collect();
        let plan = kernel::plan::PlanDocument {
            plan_id: new_ulid("c15-concurrency"),
            kind: "c07".to_string(),
            params: BTreeMap::new(),
            entries,
            stats: kernel::plan::PlanStats::default(),
            warnings: Vec::new(),
        };
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let queue = test_queue_with_concurrency(
            paths_for(&dir),
            Arc::new(|_, _| {}),
            Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(AutoOrNumber::Number(99))
            }),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan,
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert_eq!(done.entries.len(), 2);
        assert!(dst.join("a.txt").exists() && dst.join("b.txt").exists());
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "设置只在任务派发时读取一次"
        );
    }

    #[test]
    fn zip_compress_plan_executes_through_the_desktop_queue_and_undoes() {
        // UI 接入切片第五批：c10 ZIP 压缩经桌面队列专用执行器 apply→undo
        // （此前「桌面执行暂缓」的缺口）。
        use kernel::archive::{
            plan_c10_compress, ArchiveCompression, ArchiveService, PlanC10CompressInput,
        };

        let dir = TempDir::new();
        let source = dir.0.join("src");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::write(source.join("a.txt"), b"aaa").unwrap();
        fs::write(source.join("sub/b.txt"), b"bb\nbb\n").unwrap();
        let zip = dir.0.join("bundle.zip");

        let inspect = platform::archive::inspect_sources(&[source.to_string_lossy().into_owned()])
            .expect("source inspect");
        let plan = plan_c10_compress(PlanC10CompressInput {
            plan_id: new_ulid("c10-ui"),
            output: zip.to_string_lossy().into_owned(),
            sources: vec![source.to_string_lossy().into_owned()],
            compression: ArchiveCompression::Deflate,
            target_exists: false,
            source_file_count: inspect.file_count,
            source_bytes: inspect.total_bytes,
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
        })
        .expect("c10 compress plan");
        assert_eq!(plan.kind, kernel::archive::C10_KIND);

        let queue = test_queue(
            TaskPaths {
                quarantine_dir: dir.0.join("quarantine"),
                journal_path: dir.0.join("journal.jsonl"),
                queue_path: dir.0.join("tasks.json"),
                oplog_path: dir.0.join("oplog.sqlite3"),
                diag_log_path: dir.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan: plan.clone(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        assert!(zip.exists(), "压缩包已落盘");
        let entries = platform::archive::ZipArchiveService
            .inspect(&zip.to_string_lossy())
            .expect("inspect produced zip");
        assert_eq!(
            entries
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, kernel::archive::ArchiveEntryKind::File))
                .count(),
            2,
            "两个源文件进入压缩包"
        );

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert!(!zip.exists(), "撤销把压缩产物移入隔离目录");
    }

    #[test]
    fn csv_dedup_plan_executes_through_the_desktop_queue_and_undoes() {
        // UI 接入切片第四批：c11 去重计划（壳层同源事实采集）经桌面队列 apply→undo。
        use kernel::csv_dedup::{plan_c11, PlanC11File, PlanC11Input};
        use kernel::encoding::{
            InvalidSequencePolicy, PlatformPrior, SourceEncoding, TargetEncoding,
        };
        use platform::csv_merge::{csv_dedup_inspect, CsvMergeScanOptions};

        let dir = TempDir::new();
        let root = dir.0.join("csv");
        fs::create_dir_all(&root).unwrap();
        let input = root.join("names.csv");
        fs::write(&input, "name,count\napple,1\napple,1\npear,2\n").unwrap();
        let output = root.join("dedup.csv");

        let inspection = csv_dedup_inspect(
            &input,
            CsvMergeScanOptions {
                delimiter: None,
                has_header: true,
                sample_window_bytes: 4096,
                sample_blocks: 0,
                platform_prior: PlatformPrior::Other,
                source_encoding: None,
            },
        )
        .unwrap();
        let plan = plan_c11(PlanC11Input {
            plan_id: new_ulid("c11-ui"),
            target: TargetEncoding::Utf8 { bom: false },
            invalid: InvalidSequencePolicy::ReplaceAndCount,
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            key: Vec::new(),
            files: vec![PlanC11File {
                path: input.to_string_lossy().into_owned(),
                canonical_path: None,
                output: output.to_string_lossy().into_owned(),
                file_size: inspection.inspection.file_size,
                source_encoding: inspection
                    .inspection
                    .source_encoding
                    .or(Some(SourceEncoding::Utf8)),
                delimiter: inspection.inspection.delimiter,
                has_header: true,
                columns: inspection.inspection.columns,
                column_count: inspection.inspection.column_count,
                dirty_rows: inspection.inspection.dirty_rows,
                records: inspection.records,
                target_occupied: false,
            }],
        })
        .expect("c11 plan");
        assert_eq!(plan.entries.len(), 1);

        let queue = test_queue(
            TaskPaths {
                quarantine_dir: dir.0.join("quarantine"),
                journal_path: dir.0.join("journal.jsonl"),
                queue_path: dir.0.join("tasks.json"),
                oplog_path: dir.0.join("oplog.sqlite3"),
                diag_log_path: dir.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan: plan.clone(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        let body = fs::read_to_string(&output).unwrap();
        assert_eq!(
            body.lines().filter(|line| !line.is_empty()).count(),
            3,
            "表头＋去重后两条数据行：{body}"
        );

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert!(!output.exists(), "撤销把去重产物移入隔离目录");
    }

    #[test]
    fn listing_plan_streams_csv_through_the_desktop_queue_and_undoes() {
        // UI 接入切片第三批：f10 目录清单经桌面队列走 DirectoryLister 流式写出。
        let dir = TempDir::new();
        let root = dir.0.join("tree");
        let out = dir.0.join("out");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::write(root.join("a.txt"), b"aaa").unwrap();
        fs::write(root.join("sub/b.txt"), b"bb").unwrap();

        let plan = kernel::listing::plan_f10(kernel::listing::PlanF10Input {
            plan_id: new_ulid("f10-ui"),
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            files: vec![kernel::listing::PlanF10File {
                root: root.to_string_lossy().into_owned(),
                canonical_root: None,
                target: out.join("listing.csv").to_string_lossy().into_owned(),
                target_occupied: false,
                files: 2,
                dirs: 1,
                placeholders: 0,
                skipped: 0,
                max_depth: 2,
            }],
        })
        .expect("listing plan");
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: dir.0.join("quarantine"),
                journal_path: dir.0.join("journal.jsonl"),
                queue_path: dir.0.join("tasks.json"),
                oplog_path: dir.0.join("oplog.sqlite3"),
                diag_log_path: dir.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_, _| {}),
        );
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan: plan.clone(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        assert_eq!(done.summary.state, TaskState::Completed);
        let listing_path = out.join("listing.csv");
        let body = fs::read(&listing_path).unwrap();
        assert!(
            body.starts_with(&[0xEF, 0xBB, 0xBF]),
            "清单以 UTF-8 BOM 开头"
        );
        let text = String::from_utf8_lossy(&body[3..]);
        assert!(text.contains("a.txt"), "清单含文件行");
        assert!(text.contains("sub"), "清单含目录行");

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert!(
            !listing_path.exists(),
            "撤销把清单产物移入隔离目录（reverse=Quarantine）"
        );
    }

    /// edit-content 计划（c01 转码 / c02 换行 / c03 替换）经桌面队列执行：
    /// 入队 → 等终态。返回队列本身（撤销还要继续用）。
    fn apply_edit_content_plan(dir: &TempDir, plan: &PlanDocument) -> (TaskQueue, TaskDetail) {
        let queue = test_queue(paths_for(dir), Arc::new(|_, _| {}));
        let task_id = queue.enqueue_apply(
            StoredPlan {
                plan: plan.clone(),
                protected_dirs: Vec::new(),
                case_sense: CaseSense::Sensitive,
                protected_source: ProtectedSource::Params,
            },
            ApplyOptions::default(),
            None,
        );
        let done = wait_terminal(&queue, &task_id);
        (queue, done)
    }

    #[test]
    fn c01_transcode_plan_executes_through_the_desktop_queue_and_undoes() {
        // P0：c01 在桌面壳注入 TranscodeRewriter 之前一律失败——内核拒绝
        // 含 edit-content 条目却没有编辑器/重写器的执行上下文（E1002）。
        use kernel::encoding::{
            InvalidSequencePolicy, PlatformPrior, SourceEncoding, TargetEncoding,
        };
        use kernel::plan::{plan_c01, PlanC01File, PlanC01Input};

        let dir = TempDir::new();
        let input = dir.0.join("plain.txt");
        let body = "中文abc\n".as_bytes().to_vec();
        fs::write(&input, &body).unwrap();
        let plan = plan_c01(PlanC01Input {
            plan_id: new_ulid("c01-ui"),
            target: TargetEncoding::Utf8 { bom: true },
            invalid: InvalidSequencePolicy::ReplaceAndCount,
            prior: PlatformPrior::Other,
            confirmed_source: Some(SourceEncoding::Utf8),
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            files: vec![PlanC01File {
                path: input.to_string_lossy().into_owned(),
                canonical_path: None,
                file_size: body.len() as u64,
                sample: body.clone(),
            }],
        })
        .expect("c01 plan");
        assert_eq!(
            plan.entries[0].action,
            kernel::plan::PlanAction::EditContent
        );

        let (queue, done) = apply_edit_content_plan(&dir, &plan);
        assert_eq!(
            done.summary.state,
            TaskState::Completed,
            "c01 执行失败：{:?}",
            done.summary.message
        );
        let written = fs::read(&input).unwrap();
        assert!(
            written.starts_with(&[0xEF, 0xBB, 0xBF]),
            "目标 BOM 只写一次（ADR-0055 §3）"
        );
        assert_eq!(&written[3..], body.as_slice(), "BOM 之后正文逐字节不变");
        assert!(
            done.entries[0]
                .detail
                .as_deref()
                .unwrap_or_default()
                .starts_with("invalid sequences replaced: "),
            "替换计数经条目级 detail 上报（ADR-0050）"
        );

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert_eq!(fs::read(&input).unwrap(), body, "撤销还原为无 BOM 原样");
    }

    #[test]
    fn c02_line_ending_plan_executes_through_the_desktop_queue_and_undoes() {
        // P0：c02 恒产 edit-content 条目，桌面壳未注入 LineEndingRewriter 时
        // 参数/预览都正常，一点“执行”就整单失败。
        use kernel::encoding::{PlatformPrior, SourceEncoding};
        use kernel::line_endings::{
            plan_c02, LineEnding, LineEndingStructureMode, PlanC02File, PlanC02Input,
        };

        let dir = TempDir::new();
        let input = dir.0.join("notes.txt");
        fs::write(&input, b"a\nb\nc\n").unwrap();
        let path = input.to_string_lossy().into_owned();
        let structure = LineEndingStructureMode::Auto.resolve(&path);
        let inspect = platform::line_endings::inspect_line_endings(&input, structure, 4096)
            .expect("c02 inspect");
        let plan = plan_c02(PlanC02Input {
            plan_id: new_ulid("c02-ui"),
            target: LineEnding::Crlf,
            structure: LineEndingStructureMode::Auto,
            files: vec![PlanC02File {
                path,
                canonical_path: None,
                file_size: inspect.file_size,
                sample: inspect.sample,
                counts: inspect.counts,
                structure,
            }],
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            confirmed_source: Some(SourceEncoding::Utf8),
            prior: PlatformPrior::Other,
        })
        .expect("c02 plan");

        let (queue, done) = apply_edit_content_plan(&dir, &plan);
        assert_eq!(
            done.summary.state,
            TaskState::Completed,
            "c02 执行失败：{:?}",
            done.summary.message
        );
        assert_eq!(fs::read(&input).unwrap(), b"a\r\nb\r\nc\r\n");

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert_eq!(fs::read(&input).unwrap(), b"a\nb\nc\n");
    }

    #[test]
    fn c03_replace_plan_executes_through_the_desktop_queue_and_undoes() {
        // P0：c03 同 c02——恒产 edit-content 条目，缺 ReplaceRewriter 即失败。
        use kernel::replace_content::{plan_c03, CsvMode, PlanC03File, PlanC03Input, ReplaceMode};

        let dir = TempDir::new();
        let input = dir.0.join("fruit.txt");
        fs::write(&input, b"apple,apple\npear,apple\n").unwrap();
        let inspect = platform::replace_content::inspect_file(
            &input,
            ReplaceMode::Plain,
            "apple",
            "orange",
            CsvMode::Text,
            None,
            4096,
        )
        .expect("c03 inspect");
        let plan = plan_c03(PlanC03Input {
            plan_id: new_ulid("c03-ui"),
            mode: ReplaceMode::Plain,
            find: "apple".to_string(),
            replacement: "orange".to_string(),
            csv_mode: CsvMode::Text,
            files: vec![PlanC03File {
                path: input.to_string_lossy().into_owned(),
                canonical_path: None,
                file_size: inspect.file_size,
                sample: inspect.sample,
                structure: inspect.structure,
                inspect: inspect.inspect,
                readonly: platform::preflight::is_read_only(&input),
                locked: false,
            }],
            protected_dirs: Vec::new(),
            case_sense: CaseSense::Sensitive,
            confirmed_source: Some(kernel::encoding::SourceEncoding::Utf8),
            prior: kernel::encoding::PlatformPrior::Other,
            delimiter: None,
        })
        .expect("c03 plan");

        let (queue, done) = apply_edit_content_plan(&dir, &plan);
        assert_eq!(
            done.summary.state,
            TaskState::Completed,
            "c03 执行失败：{:?}",
            done.summary.message
        );
        assert_eq!(
            fs::read(&input).unwrap(),
            b"orange,orange\npear,orange\n".to_vec()
        );

        let undo_id = queue.enqueue_undo(plan.plan_id.clone());
        let undone = wait_terminal(&queue, &undo_id);
        assert_eq!(undone.summary.state, TaskState::Completed);
        assert_eq!(
            fs::read(&input).unwrap(),
            b"apple,apple\npear,apple\n".to_vec()
        );

        // 任务列表要能直接兑现「撤销」：摘要必须带 planId，否则界面只剩取消/重试。
        let page = queue.list(0, 10);
        assert_eq!(page.items.len(), 2);
        assert!(
            page.items
                .iter()
                .all(|item| item.plan_id.as_deref() == Some(plan.plan_id.as_str())),
            "apply 与 undo 两类任务都应带同一个 planId"
        );
    }

    #[test]
    fn legacy_task_snapshots_without_plan_id_still_deserialize() {
        // S03 旧快照没有 planId 字段：反序列化按 None 处理，不能因此拒绝加载队列。
        let json =
            r#"{"taskId":"t1","kind":"c09","state":"running","phase":"queued","done":0,"total":0}"#;
        let summary: TaskSummary = serde_json::from_str(json).unwrap();
        assert!(summary.plan_id.is_none());
        // `job` 也是后加的：旧快照缺该字段按 Apply 处理，不能拒绝加载队列。
        assert_eq!(summary.job, TaskJob::Apply);
    }

    #[test]
    fn legacy_snapshots_recover_job_from_the_stored_job() {
        // 升级前的 S03 快照没有 `job` 字段。若只按反序列化缺省当执行任务，
        // 一个中断的**回滚**任务会在恢复后被给出「重试失败项」与二次「撤销」——
        // 两者都被壳层拒（retryTask 只接受 apply；回滚是终态）。以 StoredJob 为准重算。
        let temp = TempDir::new();
        let queue_path = temp.0.join("tasks.json");
        fs::write(
            &queue_path,
            r#"{"tasks":[{"summary":{"taskId":"t-undo","kind":"f12","state":"running","phase":"executing","done":1,"total":2},"job":{"job":"undo","plan_id":"01PLANJ"},"entries":[]}]}"#,
        )
        .unwrap();
        let queue = test_queue(
            TaskPaths {
                quarantine_dir: temp.0.join("quarantine"),
                journal_path: temp.0.join("journal.jsonl"),
                queue_path: queue_path.clone(),
                oplog_path: temp.0.join("oplog.sqlite3"),
                diag_log_path: temp.0.join("logs/diagnostic.log"),
            },
            Arc::new(|_event, _payload| {}),
        );
        let detail = queue.get("t-undo").expect("legacy undo task recovered");
        assert_eq!(detail.summary.job, TaskJob::Undo);
        assert_eq!(detail.summary.kind, "f12", "kind 仍是计划功能码");
        assert_eq!(detail.summary.state, TaskState::Interrupted);
        // 重算后仍会写回快照：下一次加载不再依赖 StoredJob 推导。
        let rewritten = queue.get("t-undo").unwrap().summary;
        let wire = serde_json::to_value(&rewritten).unwrap();
        assert_eq!(wire["job"], Value::String("undo".to_string()));
    }

    fn insert_control_task(queue: &TaskQueue, task_id: &str) {
        let summary = TaskSummary {
            task_id: task_id.to_string(),
            kind: "c09".to_string(),
            job: TaskJob::Apply,
            state: TaskState::Queued,
            phase: ProgressPhase::Queued,
            done: 0,
            total: 0,
            plan_id: None,
            started_at: None,
            finished_at: None,
            message: None,
            entry_done: None,
            entry_total: None,
        };
        let mut state = queue.inner.state.lock().unwrap();
        state.tasks.insert(
            task_id.to_string(),
            TaskRecord {
                summary,
                plan_id: new_ulid("control-plan"),
                control: Arc::new(TaskControl::default()),
                entries: Vec::new(),
                job: StoredJob::Undo {
                    plan_id: new_ulid("control-undo"),
                },
                recoverable_from: None,
                progress_gate: ProgressGate::default(),
            },
        );
        state.order.push(task_id.to_string());
    }
}
