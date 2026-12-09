//! 运行期扩展宿主:每个扩展一个 worker,线程内跑 Wasm 组件。
//!
//! 扩展是标准 WebAssembly 组件(WASI 0.3 组件模型):宿主按 `lueying.wit`
//! 契约类型化调用 `init`/`command`/`appearance`,宿主服务以 WIT 导入提供。
//!
//! 命令与外观都在 worker 上串行执行;宿主服务是阻塞调用:宿主把调用交给
//! 服务缝的提供者,等它经 [`Done`] 回传,期间不碰引擎线程。
//!
//! # ABI
//!
//! - 命令:`entry.command(id, args)` 收参数 JSON,回结果 JSON。
//! - 外观:`entry.appearance(scene)` 收场景 JSON,回补丁 JSON 或空。
//! - 服务:WIT 导入接口按包路径镜像;服务接口全量链接,同意之后调用一律放行。
//!
//! # 边界
//!
//! - 回调到期时用 Wasmtime epoch 中断执行。
//! - 隐私场景([`SceneIn::private`])只派发给服务端列出的收件人,名单外的扩展收不到。
//! - 清单没有任何命令且不提供外观的包,加载期就拒绝。
//!
//! 打包与作者侧 SDK 见 `crates/ext` 的 `guest` 模块;完整记录见 `docs/extensions/wasm.md`。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wasmtime::Engine;

use crate::proto::{SceneIn, ScenePatch};

use crate::host::Manifest;
use crate::host::Registry;
use crate::manifest::Service;

/// worker 线程栈:wasmtime 的 wasm 值栈(默认 512 KiB)与宿主函数的 serde
/// 解析都装在它里面。
const WORKER_STACK: usize = 2 << 20;

pub(super) const DEFAULT_SERVICE_TIMEOUT: Duration = Duration::from_secs(10);
// 普通命令可以打开面板等待用户操作，沿用面板调用的最长时限。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// 一个 worker 的运行指标快照。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostMetrics {
    /// 命令/外观调用次数。
    pub dispatches: u64,
    /// 单次调用最慢耗时(微秒)。
    pub dispatch_peak_us: u64,
}

#[derive(Default)]
pub(crate) struct Metrics {
    pub(crate) dispatches: AtomicU64,
    pub(crate) dispatch_peak_us: AtomicU64,
}

impl Metrics {
    fn snapshot(&self) -> HostMetrics {
        HostMetrics {
            dispatches: self.dispatches.load(Ordering::Relaxed),
            dispatch_peak_us: self.dispatch_peak_us.load(Ordering::Relaxed),
        }
    }
}

/// 一条命令的最终结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    /// 提交时分配的序号;同一扩展内递增。
    pub seq: u64,
    /// 命令短 id。
    pub command: String,
    /// JSON 结果或错误文本。
    pub result: Result<String, String>,
}

/// worker 的任务。命令结果走独立通道,外观结果按请求回传。
enum Job {
    Command {
        seq: u64,
        id: String,
        args: String,
        deadline: Instant,
        reply: Option<mpsc::Sender<Result<String, String>>>,
    },
    Appearance {
        scene: SceneIn,
        deadline: Instant,
        reply: mpsc::Sender<Result<Option<ScenePatch>, String>>,
    },
    Shutdown,
}

#[derive(Default)]
pub(super) struct Cancellation {
    pub(super) stopped: AtomicBool,
    pub(super) wake: tokio::sync::Notify,
}

impl Cancellation {
    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(super) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

/// 一个扩展的 worker 句柄。
pub struct Worker {
    jobs: mpsc::Sender<Job>,
    results: mpsc::Receiver<Finished>,
    handle: Option<JoinHandle<()>>,
    watchdog: Option<JoinHandle<()>>,
    engine: Engine,
    cancelled: Arc<Cancellation>,
    metrics: Arc<Metrics>,
    pending: Arc<AtomicUsize>,
    has_appearance: bool,
    seq: AtomicU64,
}

impl Worker {
    /// 一个扩展的模块起一个 worker;加载失败时返回错误,线程已回收。
    ///
    /// 格式与入口在编译前检查:都是常数时间的判断,坏模块报模块的错,
    /// 空入口不必等大组件编完才发现。引擎与组件在调用线程上编译,编译大
    /// 组件(JS 引擎、CPython 之类)要几分钟,不占 worker 线程。
    pub(crate) fn spawn(
        wasm: Vec<u8>,
        manifest: Arc<Manifest>,
        services: Arc<Registry>,
    ) -> Result<Self, String> {
        if !crate::host::component::is_component(&wasm) {
            return Err("不是 WebAssembly 组件:核心模块要用 wasm-tools component new 打包".into());
        }
        if manifest.commands().is_empty() && !manifest.is_appearance() {
            return Err(format!("扩展 {} 没有可调用的入口", manifest.id));
        }
        let engine = crate::host::component::build_engine()?;
        let component = crate::host::component::build_component(&engine, &wasm)?;
        let (jobs_tx, jobs_rx) = mpsc::channel();
        let (results_tx, results) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(Cancellation::default());
        let pending = Arc::new(AtomicUsize::new(0));
        let metrics = Arc::new(Metrics::default());
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_pending = Arc::clone(&pending);
        let worker_metrics = Arc::clone(&metrics);
        let caller = manifest.id.clone();
        let has_appearance = manifest.is_appearance();
        let (deadlines, schedule) = mpsc::channel();
        let watchdog_engine = engine.clone();
        let watchdog = std::thread::Builder::new()
            .name(format!("ext-deadline-{caller}"))
            .spawn(move || watch_deadlines(watchdog_engine, schedule))
            .map_err(|error| format!("扩展 {caller} 计时线程启动失败: {error}"))?;
        let worker_engine = engine.clone();
        let handle = std::thread::Builder::new()
            .name(format!("ext-wasm-{caller}"))
            .stack_size(WORKER_STACK)
            .spawn(move || {
                let mut guest = match crate::host::component::ComponentGuest::new(
                    worker_engine,
                    component,
                    manifest,
                    services,
                    Arc::clone(&worker_cancelled),
                    worker_metrics,
                    deadlines,
                ) {
                    Ok(guest) => {
                        let _ = ready_tx.send(Ok(()));
                        guest
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                while !worker_cancelled.is_stopped() {
                    match jobs_rx.recv() {
                        Ok(Job::Command {
                            seq,
                            id,
                            args,
                            deadline,
                            reply,
                        }) => {
                            let result = guest.command(&id, &args, deadline);
                            worker_pending.fetch_sub(1, Ordering::Relaxed);
                            match reply {
                                Some(reply) => {
                                    let _ = reply.send(result);
                                }
                                None => {
                                    let _ = results_tx.send(Finished {
                                        seq,
                                        command: id,
                                        result,
                                    });
                                }
                            }
                        }
                        Ok(Job::Appearance {
                            scene,
                            deadline,
                            reply,
                        }) => {
                            let result = guest.appearance(&scene, deadline);
                            let _ = reply.send(result);
                        }
                        Ok(Job::Shutdown) | Err(_) => break,
                    }
                }
            })
            .map_err(|error| format!("扩展 {caller} worker 启动失败: {error}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                jobs: jobs_tx,
                results,
                handle: Some(handle),
                watchdog: Some(watchdog),
                engine,
                cancelled,
                metrics,
                pending,
                has_appearance,
                seq: AtomicU64::new(0),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                let _ = watchdog.join();
                Err(error)
            }
            // 线程在就绪前退出只可能是 panic:发送端随之丢弃。
            Err(_) => {
                let _ = handle.join();
                let _ = watchdog.join();
                Err(format!("扩展 {caller} worker 没有就绪"))
            }
        }
    }

    /// 提交一条命令;结果稍后从 [`Worker::drain_results`] 取。
    pub(crate) fn command(&self, id: &str, args: &str) -> Result<u64, String> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        // 提交即标记忙:排队中的命令也要让外观派发跳过,避免白等一次超时。
        self.pending.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.jobs.send(Job::Command {
            seq,
            id: id.to_string(),
            args: args.to_string(),
            deadline: Instant::now() + COMMAND_TIMEOUT,
            reply: None,
        }) {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return Err(format!("扩展 worker 已退出: {error}"));
        }
        Ok(seq)
    }

    /// 提交一条命令并等它跑完;测试与同步调用方用。
    pub(crate) fn command_wait(
        &self,
        id: &str,
        args: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + timeout.min(COMMAND_TIMEOUT);
        let (reply, answer) = mpsc::channel();
        self.pending.fetch_add(1, Ordering::Relaxed);
        if let Err(error) = self.jobs.send(Job::Command {
            seq: 0,
            id: id.to_string(),
            args: args.to_string(),
            deadline,
            reply: Some(reply),
        }) {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return Err(format!("扩展 worker 已退出: {error}"));
        }
        answer
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| format!("命令 {id} 等待超时"))?
    }

    /// 派发一次外观;worker 忙时返回 `None`,不把长命令算成外观超时。
    pub(crate) fn appearance(
        &self,
        scene: &SceneIn,
        deadline: Instant,
    ) -> Option<Result<Option<ScenePatch>, String>> {
        if self.busy() || Instant::now() >= deadline {
            return None;
        }
        let (reply, answer) = mpsc::channel();
        if self
            .jobs
            .send(Job::Appearance {
                scene: scene.clone(),
                deadline,
                reply,
            })
            .is_err()
        {
            return Some(Err("扩展 worker 已退出".into()));
        }
        Some(
            answer
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| Err(format!("扩展外观等待失败: {error}"))),
        )
    }

    /// 取走已经完成的命令结果。
    pub(crate) fn drain_results(&self) -> Vec<Finished> {
        let mut out = Vec::new();
        while let Ok(result) = self.results.try_recv() {
            out.push(result);
        }
        out
    }

    /// 是否有命令正在执行。
    pub(crate) fn busy(&self) -> bool {
        self.pending.load(Ordering::Relaxed) != 0
    }

    /// 是否声明并导出了外观。
    pub(crate) fn has_appearance(&self) -> bool {
        self.has_appearance
    }

    /// 当前指标快照。
    pub(crate) fn metrics(&self) -> HostMetrics {
        self.metrics.snapshot()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancelled.stop();
        self.engine.increment_epoch();
        let _ = self.jobs.send(Job::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

fn watch_deadlines(engine: Engine, schedule: mpsc::Receiver<Option<Instant>>) {
    let mut deadline: Option<Instant> = None;
    loop {
        match deadline {
            Some(at) => match schedule.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(next) => deadline = next,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    engine.increment_epoch();
                    deadline = None;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match schedule.recv() {
                Ok(next) => deadline = next,
                Err(_) => break,
            },
        }
    }
}

/// 服务的宿主等待时限。面板要等用户操作,识别要跑满传输时限,单独放宽。
pub(crate) fn timeout_for(service: Service, method: &str) -> Duration {
    match (service, method) {
        (Service::Panel, "show") => COMMAND_TIMEOUT,
        (Service::Ocr, "recognize") => Duration::from_secs(120),
        (Service::Capture, "shot") => Duration::from_secs(30),
        (Service::Network, "fetch") => Duration::from_secs(140),
        (Service::Audio, "record") => Duration::from_secs(40),
        (Service::Asr, "recognize") => Duration::from_secs(120),
        _ => DEFAULT_SERVICE_TIMEOUT,
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
