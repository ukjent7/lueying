//! 组件宿主:WASI 0.3 组件模型的原生绑定(wasm ABI v2)。
//!
//! 扩展必须是标准 WebAssembly 组件(核心模块用 `wasm-tools component new`
//! 打包);12 个服务接口全量链接(非 Rust 工具链不裁剪导入),调用一律放行:
//! 授权在安装时由用户一次性同意;同意之后服务调用按清单放行,唯独联网逐请求核对白名单。
//! 宿主服务阻塞在扩展
//! 自己的 worker 线程上,失败以 result 的 Err 分支回给扩展并记入失败槽(吞错
//! 保护)。
//!
//! 绑定全部由 [`bindgen!`] 从 `lueying.wit` 生成:导入接口按包路径镜像
//! (`lueying:ext/clipboard` → [`lueying::ext::clipboard`]),世界级导出
//! ([`Extension`])在根。生成的 record 带 serde 派生,桥接层走 JSON 值与
//! [`Registry`] 互通。
//!
//! WASI 0.2 也挂在 linker 上,给非 Rust 工具链的组件用;能力全关(无文件、
//! 无网络、无环境变量、无标准流),只有时钟与随机。

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use futures_util::future::{Either, select};
use wasmtime::component::{Component, HasSelf, Linker, ResourceTable};
use wasmtime::{Engine, Store, UpdateDeadline};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use crate::manifest::{Manifest, NetworkGrant, Service};
use crate::proto::{SceneIn, ScenePatch};

use crate::host::services::Registry;
use crate::host::worker::{Cancellation, DEFAULT_SERVICE_TIMEOUT, Metrics, timeout_for};

wasmtime::component::bindgen!({
    path: "lueying.wit",
    world: "extension",
    exports: { default: async },
    additional_derives: [serde::Serialize, serde::Deserialize],
});

/// 组件 guest 的宿主状态:每个扩展一份,12 个服务接口的实现都挂在它上面。
pub struct GuestState {
    caller: String,
    /// 清单的联网白名单;没声明 `network` 的扩展是 `None`,一次联网都不许。
    network: Option<NetworkGrant>,
    services: Arc<Registry>,
    cancelled: Arc<Cancellation>,
    deadline: Instant,
    /// 本次调用里失败的服务;guest 仍返回成功时用它把这次调用判失败。
    failure: Arc<Mutex<Option<String>>>,
    /// WASI 0.2 状态:非 Rust 工具链的组件会导入;能力全关,只有时钟与随机。
    table: ResourceTable,
    wasi: WasiCtx,
}

impl WasiView for GuestState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl GuestState {
    /// 服务调用的公共路径:按服务与方法取时限、失败记槽。
    fn call(&mut self, service: &str, method: &str, args: &str) -> Result<String, String> {
        let service_enum = Service::ALL
            .iter()
            .copied()
            .find(|s| s.key() == service)
            .ok_or_else(|| format!("未知服务 {service:?}"))?;
        let time_left = self.deadline.saturating_duration_since(Instant::now());
        if time_left.is_zero() || self.cancelled.is_stopped() {
            return Err("扩展运行已超时或取消".into());
        }
        let timeout = time_left.min(timeout_for(service_enum, method));
        let result = self.services.call_cancellable(
            &self.caller,
            service,
            method,
            args,
            timeout,
            Some(&self.cancelled.stopped),
        );
        if let Err(error) = &result
            && let Ok(mut slot) = self.failure.lock()
        {
            *slot = Some(error.clone());
        }
        result
    }

    fn parse<T: serde::de::DeserializeOwned>(value: &str, what: &str) -> Result<T, String> {
        serde_json::from_str(value).map_err(|error| format!("{what}解析失败: {error}"))
    }

    fn args<T: serde::Serialize>(options: &T) -> Result<String, String> {
        serde_json::to_string(options).map_err(|error| format!("参数序列化失败: {error}"))
    }
}

// 桥接:12 个服务接口,生成类型 ↔ Registry 的 JSON 契约。

impl lueying::ext::capture::Host for GuestState {
    fn shot(
        &mut self,
        options: lueying::ext::capture::ShotOptions,
    ) -> Result<lueying::ext::capture::ShotResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("capture", "shot", &args)?;
        Self::parse(&value, "截图结果")
    }
}

impl lueying::ext::ocr::Host for GuestState {
    fn recognize(
        &mut self,
        options: lueying::ext::ocr::RecognizeOptions,
    ) -> Result<lueying::ext::ocr::RecognizeResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("ocr", "recognize", &args)?;
        Self::parse(&value, "识别结果")
    }
}

impl lueying::ext::clipboard::Host for GuestState {
    fn read(&mut self) -> Result<lueying::ext::clipboard::ReadResult, String> {
        let value = self.call("clipboard", "read", "{}")?;
        Self::parse(&value, "剪贴板结果")
    }

    fn write(&mut self, options: lueying::ext::clipboard::WriteOptions) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("clipboard", "write", &args)
    }

    fn history(
        &mut self,
        options: lueying::ext::clipboard::HistoryOptions,
    ) -> Result<lueying::ext::clipboard::HistoryResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("clipboard", "history", &args)?;
        Self::parse(&value, "剪贴板历史")
    }

    fn remember(
        &mut self,
        options: lueying::ext::clipboard::RememberOptions,
    ) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("clipboard", "remember", &args)
    }

    fn clear(&mut self) -> Result<String, String> {
        self.call("clipboard", "clear", "{}")
    }
}

impl lueying::ext::store::Host for GuestState {
    fn get(
        &mut self,
        options: lueying::ext::store::GetOptions,
    ) -> Result<lueying::ext::store::GetResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("store", "get", &args)?;
        Self::parse(&value, "存储读取")
    }

    fn set(&mut self, options: lueying::ext::store::SetOptions) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("store", "set", &args)
    }

    fn remove(&mut self, options: lueying::ext::store::RemoveOptions) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("store", "remove", &args)
    }

    fn list(&mut self) -> Result<lueying::ext::store::ListResult, String> {
        let value = self.call("store", "list", "{}")?;
        Self::parse(&value, "存储键表")
    }
}

impl lueying::ext::output::Host for GuestState {
    fn deliver(
        &mut self,
        options: lueying::ext::output::DeliverOptions,
    ) -> Result<lueying::ext::output::DeliverResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("output", "deliver", &args)?;
        Self::parse(&value, "上屏结果")
    }
}

impl lueying::ext::panel::Host for GuestState {
    fn show(
        &mut self,
        options: lueying::ext::panel::ShowOptions,
    ) -> Result<lueying::ext::panel::ShowResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("panel", "show", &args)?;
        Self::parse(&value, "面板结果")
    }
}

impl lueying::ext::hotkey::Host for GuestState {
    fn register(
        &mut self,
        options: lueying::ext::hotkey::RegisterOptions,
    ) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("hotkey", "register", &args)
    }

    fn unregister(
        &mut self,
        options: lueying::ext::hotkey::UnregisterOptions,
    ) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("hotkey", "unregister", &args)
    }

    fn press(&mut self, options: lueying::ext::hotkey::PressOptions) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("hotkey", "press", &args)
    }
}

impl lueying::ext::notify::Host for GuestState {
    fn show(&mut self, options: lueying::ext::notify::ShowOptions) -> Result<String, String> {
        let args = Self::args(&options)?;
        self.call("notify", "show", &args)
    }
}

impl lueying::ext::network::Host for GuestState {
    fn fetch(
        &mut self,
        options: lueying::ext::network::FetchOptions,
    ) -> Result<lueying::ext::network::FetchResult, String> {
        // 白名单在宿主侧逐请求核对:不在清单名单里的网址直接拒绝,不碰网络。
        if !self
            .network
            .as_ref()
            .is_some_and(|grant| grant.allows(&options.url))
        {
            return Err(format!(
                "联网被拒:{} 不在清单的 network.allow 白名单内",
                options.url
            ));
        }
        let args = Self::args(&options)?;
        let value = self.call("network", "fetch", &args)?;
        Self::parse(&value, "联网结果")
    }
}

impl lueying::ext::context::Host for GuestState {
    fn selection(&mut self) -> Result<lueying::ext::context::SelectionResult, String> {
        let value = self.call("context", "selection", "{}")?;
        Self::parse(&value, "选中内容")
    }
}

impl lueying::ext::audio::Host for GuestState {
    fn record(
        &mut self,
        options: lueying::ext::audio::RecordOptions,
    ) -> Result<lueying::ext::audio::RecordResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("audio", "record", &args)?;
        Self::parse(&value, "录音结果")
    }
}

impl lueying::ext::asr::Host for GuestState {
    fn recognize(
        &mut self,
        options: lueying::ext::asr::RecognizeOptions,
    ) -> Result<lueying::ext::asr::RecognizeResult, String> {
        let args = Self::args(&options)?;
        let value = self.call("asr", "recognize", &args)?;
        Self::parse(&value, "语音识别结果")
    }
}

/// 一个组件扩展的常驻句柄:引擎、存储与类型化绑定都归 worker 线程所有。
pub(crate) struct ComponentGuest {
    runtime: tokio::runtime::Runtime,
    store: Store<GuestState>,
    bindings: Extension,
    metrics: Arc<Metrics>,
    deadlines: mpsc::Sender<Option<Instant>>,
}

impl ComponentGuest {
    /// 装载组件并跑 init。
    ///
    /// 引擎与组件由调用方先行编译(见 [`build_engine`]/[`build_component`])。
    pub(super) fn new(
        engine: Engine,
        component: Component,
        manifest: Arc<Manifest>,
        services: Arc<Registry>,
        cancelled: Arc<Cancellation>,
        metrics: Arc<Metrics>,
        deadlines: mpsc::Sender<Option<Instant>>,
    ) -> Result<Self, String> {
        let state = GuestState {
            caller: manifest.id.clone(),
            network: manifest.network.clone(),
            services,
            cancelled: Arc::clone(&cancelled),
            deadline: Instant::now(),
            failure: Arc::new(Mutex::new(None)),
            table: ResourceTable::new(),
            wasi: WasiCtx::builder().build(),
        };
        let mut store = Store::new(&engine, state);
        store.epoch_deadline_callback(|store| {
            let state = store.data();
            // A timer for an earlier call can arrive as the next call starts.
            Ok(
                if state.cancelled.is_stopped() || Instant::now() >= state.deadline {
                    UpdateDeadline::Interrupt
                } else {
                    UpdateDeadline::Continue(1)
                },
            )
        });

        // 12 个服务接口全部进 linker:非 Rust 工具链(componentize-qjs、
        // componentize-py)按整个世界生成导入,不做裁剪。同意之后调用直接放行。
        let mut linker = Linker::new(&engine);
        lueying::ext::capture::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 capture 链接失败: {error}"))?;
        lueying::ext::ocr::add_to_linker::<GuestState, HasSelf<GuestState>>(&mut linker, |state| {
            state
        })
        .map_err(|error| format!("服务 ocr 链接失败: {error}"))?;
        lueying::ext::clipboard::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 clipboard 链接失败: {error}"))?;
        lueying::ext::store::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 store 链接失败: {error}"))?;
        lueying::ext::output::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 output 链接失败: {error}"))?;
        lueying::ext::panel::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 panel 链接失败: {error}"))?;
        lueying::ext::hotkey::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 hotkey 链接失败: {error}"))?;
        lueying::ext::notify::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 notify 链接失败: {error}"))?;
        lueying::ext::network::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 network 链接失败: {error}"))?;
        lueying::ext::context::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 context 链接失败: {error}"))?;
        lueying::ext::audio::add_to_linker::<GuestState, HasSelf<GuestState>>(
            &mut linker,
            |state| state,
        )
        .map_err(|error| format!("服务 audio 链接失败: {error}"))?;
        lueying::ext::asr::add_to_linker::<GuestState, HasSelf<GuestState>>(&mut linker, |state| {
            state
        })
        .map_err(|error| format!("服务 asr 链接失败: {error}"))?;
        // 非 Rust 工具链(componentize-py、带 stdio 的 JS 等)编出的组件会
        // 导入 WASI 0.2。导入即可用,但能力全关——
        // 无参数、无环境变量、无文件、无网络、无标准流,只有时钟与随机;
        // 联网仍只能走宿主的 network 服务。
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .map_err(|error| format!("WASI 链接失败: {error}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("扩展异步运行时启动失败: {error}"))?;
        let deadline = Instant::now() + DEFAULT_SERVICE_TIMEOUT;
        Self::arm(&mut store, &deadlines, deadline)?;
        let (bindings, init) = run_until(&runtime, &cancelled, deadline, async {
            let bindings = Extension::instantiate_async(&mut store, &component, &linker)
                .await
                .map_err(|error| {
                    format!("组件实例化失败: {}", explain_link_error(&error.to_string()))
                })?;
            let init = bindings
                .entry()
                .call_init(&mut store)
                .await
                .map_err(|error| format!("扩展 init 失败: {error}"))?
                .map_err(|error| format!("扩展 init 返回错误: {error}"));
            Ok((bindings, init))
        })?;
        let mut guest = Self {
            runtime,
            store,
            bindings,
            metrics,
            deadlines,
        };
        guest.finish_call(init)?;
        Ok(guest)
    }

    fn arm(
        store: &mut Store<GuestState>,
        deadlines: &mpsc::Sender<Option<Instant>>,
        deadline: Instant,
    ) -> Result<(), String> {
        store.data_mut().deadline = deadline;
        store.set_epoch_deadline(1);
        if store.data().cancelled.is_stopped() || Instant::now() >= deadline {
            return Err("扩展运行已超时或取消".into());
        }
        deadlines
            .send(Some(deadline))
            .map_err(|_| "扩展计时线程已退出".into())
    }

    fn finish_call<T>(&mut self, outcome: Result<T, String>) -> Result<T, String> {
        let _ = self.deadlines.send(None);
        let result = self.harvest_failure(outcome);
        let state = self.store.data();
        if state.cancelled.is_stopped() || Instant::now() >= state.deadline {
            return Err("扩展运行已超时或取消".into());
        }
        result
    }

    /// 跑一条命令;服务失败经失败槽判死,不被吞掉。
    pub(crate) fn command(
        &mut self,
        id: &str,
        args: &str,
        deadline: Instant,
    ) -> Result<String, String> {
        Self::arm(&mut self.store, &self.deadlines, deadline)?;
        let started = Instant::now();
        let cancelled = Arc::clone(&self.store.data().cancelled);
        let entry = self.bindings.entry();
        let outcome = run_until(&self.runtime, &cancelled, deadline, async {
            entry
                .call_command(&mut self.store, id, args)
                .await
                .map_err(|error| format!("扩展命令执行失败: {error}"))
                .flatten()
        });
        self.note(started);
        self.finish_call(outcome)
    }

    /// 跑一帧外观;`None` 表示这一帧不改。
    pub(crate) fn appearance(
        &mut self,
        scene: &SceneIn,
        deadline: Instant,
    ) -> Result<Option<ScenePatch>, String> {
        let scene_json =
            serde_json::to_string(scene).map_err(|error| format!("场景序列化失败: {error}"))?;
        Self::arm(&mut self.store, &self.deadlines, deadline)?;
        let started = Instant::now();
        let cancelled = Arc::clone(&self.store.data().cancelled);
        let entry = self.bindings.entry();
        let outcome = run_until(&self.runtime, &cancelled, deadline, async {
            entry
                .call_appearance(&mut self.store, &scene_json)
                .await
                .map_err(|error| format!("扩展外观执行失败: {error}"))
                .flatten()
        });
        self.note(started);
        let json = self.finish_call(outcome)?;
        json.map(|json| ScenePatch::parse(&json))
            .transpose()
            .map_err(|error| format!("外观补丁解析失败: {error}"))
    }

    /// 记一次派发的指标:次数与耗时峰值。
    fn note(&self, started: Instant) {
        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.metrics.dispatches.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .dispatch_peak_us
            .fetch_max(elapsed_us, Ordering::Relaxed);
    }

    /// 命令成功且失败槽有值 → 判失败;命令本身 Err → 原样透传。
    fn harvest_failure<T>(&mut self, result: Result<T, String>) -> Result<T, String> {
        let failure = self.store.data().failure.lock().expect("失败槽锁").take();
        settle(result, failure)
    }
}

/// 失败槽结算:guest 自己的错误优先,其次才是被 guest 吞掉的服务失败。
pub(crate) fn settle<T>(result: Result<T, String>, failure: Option<String>) -> Result<T, String> {
    match (result, failure) {
        (Err(error), _) => Err(error),
        (Ok(_), Some(failure)) => Err(failure),
        (Ok(value), None) => Ok(value),
    }
}

/// 中断等待 WASI 服务的异步调用。CPU 执行由 epoch 计时线程中断。
fn run_until<T>(
    runtime: &tokio::runtime::Runtime,
    cancelled: &Cancellation,
    deadline: Instant,
    call: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    runtime.block_on(async {
        let call = pin!(tokio::time::timeout_at(deadline.into(), call));
        let stop = pin!(cancelled.wake.notified());
        match select(stop, call).await {
            Either::Left(_) => Err("扩展已取消".into()),
            Either::Right((Ok(result), _)) => result,
            Either::Right((Err(_), _)) => Err("扩展运行超时".into()),
        }
    })
}

/// 载入判定:组件魔数(版本段 0x0d)为真。
pub(crate) fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[4..8] == [0x0d, 0x00, 0x01, 0x00]
}

/// 建 wasm 引擎;编译前的调用方步骤,失败即加载失败。
pub(crate) fn build_engine() -> Result<Engine, String> {
    let mut config = wasmtime::Config::default();
    config.wasm_component_model(true).epoch_interruption(true);
    Engine::new(&config).map_err(|error| format!("组件引擎启动失败: {error}"))
}

/// 编译组件;大组件(JS 引擎、CPython)可能耗时数分钟,放调用线程做。
pub(crate) fn build_component(engine: &Engine, wasm: &[u8]) -> Result<Component, String> {
    Component::new(engine, wasm).map_err(|error| format!("组件装载失败: {error}"))
}

/// 把实例化错误翻译成人话:契约不符(版本不对、缺导出)给指路。
/// 服务接口已全量链接,再出现 `lueying:ext/<服务>` 的链接错误只会是
/// 契约版本不匹配。
fn explain_link_error(text: &str) -> String {
    for service in Service::ALL {
        if text.contains(&format!("lueying:ext/{}", service.key())) {
            return format!(
                "扩展契约与宿主不符(服务 {}):组件要用 lueying:ext@2.0.0 编译",
                service.key()
            );
        }
    }
    text.to_string()
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn suspended_call_stops_when_cancelled_or_expired() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let pending = std::future::pending::<Result<(), String>>;
        let expired = run_until(
            &runtime,
            &Cancellation::default(),
            Instant::now(),
            pending(),
        );
        assert!(expired.unwrap_err().contains("超时"));

        let cancellation = Cancellation::default();
        cancellation.stop();
        let stopped = run_until(
            &runtime,
            &cancellation,
            Instant::now() + DEFAULT_SERVICE_TIMEOUT,
            pending(),
        );
        assert!(stopped.unwrap_err().contains("取消"));
    }

    #[test]
    fn epoch_tick_interrupts_wasm_execution() {
        let engine = build_engine().unwrap();
        let module = wasmtime::Module::new(&engine, "(module (func (export \"ping\")))").unwrap();
        let mut store = Store::new(&engine, ());
        store.set_epoch_deadline(1);
        let instance = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
        let ping = instance
            .get_typed_func::<(), ()>(&mut store, "ping")
            .unwrap();
        ping.call(&mut store, ()).unwrap();
        engine.increment_epoch();
        let error = ping.call(&mut store, ()).unwrap_err();
        assert_eq!(
            error.downcast_ref::<wasmtime::Trap>(),
            Some(&wasmtime::Trap::Interrupt)
        );
    }
}
