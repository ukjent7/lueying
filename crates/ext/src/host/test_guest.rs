//! 测试用的临时包目录、清单与组件测试客人加载。
//!
//! 行为客人是一个真实 SDK 编出的组件(`tests/fixture-guest`,CI 打包),
//! 命令与外观覆盖错误、trap 与宿主服务路径。环境变量
//! `LUEYING_FIXTURE_WASM` / `LUEYING_FIXTURE_B_WASM` 指向打包好的组件;
//! 本机没有产物时行为测试跳过(CI 是门禁)。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;

use crate::host::worker::Worker;
use crate::host::{Manifest, Pack, Registry, Runtime};

/// 测试客人外观补丁的固定主题色(fixture A)。
pub(crate) const FIXTURE_ACCENT: u32 = 0x10_20_30;
/// 变体 B 外观补丁的主题色;热重载与合并顺序用它与 A 区分。
pub(crate) const FIXTURE_B_ACCENT: u32 = 0x20_40_60;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// 一个临时目录;测试结束自动删除。
pub(crate) struct Temp(PathBuf);

impl Temp {
    pub(crate) fn new(name: &str) -> Self {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lueying-ext-{}-{}-{name}",
            std::process::id(),
            unique
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("建临时目录");
        Self(path)
    }

    pub(crate) fn pack(&self, id: &str) -> PathBuf {
        self.0.join(id)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 写一个包目录:清单 + `extension.wasm`。
pub(crate) fn write_pack(dir: &Path, manifest: &str, wasm: impl AsRef<[u8]>) {
    std::fs::create_dir_all(dir).expect("建包目录");
    std::fs::write(dir.join("manifest.json"), manifest).expect("写清单");
    std::fs::write(dir.join("extension.wasm"), wasm.as_ref()).expect("写 Wasm");
}

/// 测试里等一次 worker 调用的统一预算。
pub(crate) const WAIT: Duration = Duration::from_secs(5);

/// 建一份测试清单;`appearance` 与命令二选一。
pub(crate) fn manifest(id: &str, appearance: bool, commands: &[(&str, &str)]) -> Arc<Manifest> {
    let text = if appearance && commands.is_empty() {
        appearance_manifest(id)
    } else {
        command_manifest(id, commands)
    };
    Arc::new(Manifest::parse(text.as_bytes()).expect("清单"))
}

/// 起一个测试 worker;失败给可读错误。
pub(crate) fn worker(wasm: &[u8], manifest: Arc<Manifest>) -> Result<Worker, String> {
    Worker::spawn(wasm.to_vec(), manifest, Arc::new(Registry::new()))
}

/// 加载一个测试包目录。
pub(crate) fn load_pack(dir: &Path) -> Pack {
    Pack::load(dir).expect("加载扩展")
}

/// 写一个命令包。
pub(crate) fn write_command_pack(dir: &Path, id: &str, wasm: &[u8]) {
    write_pack(dir, &command_manifest(id, &[("run", "运行")]), wasm);
}

/// 写一个外观包。
pub(crate) fn write_appearance_pack(temp: &Temp, id: &str, wasm: &[u8]) {
    write_pack(&temp.pack(id), &appearance_manifest(id), wasm);
}

/// 按顺序打开测试运行期。
pub(crate) fn runtime(temp: &Temp, order: &[&str]) -> (Runtime, Vec<String>) {
    let ids: Vec<String> = order.iter().map(|id| (*id).to_string()).collect();
    Runtime::open_with(temp.root(), &ids, Arc::new(Registry::new()))
}

/// 一份带命令的清单;测试客人可用 notify,清单相应声明。
pub(crate) fn command_manifest(id: &str, commands: &[(&str, &str)]) -> String {
    json!({
        "id": id,
        "name": "演示",
        "version": "1.0.0",
        "api": 4,
        "wasm": "extension.wasm",
        "needs": ["notify"],
        "activate": {
            "commands": commands
                .iter()
                .map(|(id, title)| json!({ "id": id, "title": title }))
                .collect::<Vec<_>>()
        }
    })
    .to_string()
}

/// 一份声明 `engine` 的命令清单;engine 标志的载入路径用。
pub(crate) fn engine_command_manifest(id: &str, commands: &[(&str, &str)]) -> String {
    json!({
        "id": id,
        "name": "演示",
        "version": "1.0.0",
        "api": 4,
        "wasm": "extension.wasm",
        "engine": true,
        "needs": ["notify"],
        "activate": {
            "commands": commands
                .iter()
                .map(|(id, title)| json!({ "id": id, "title": title }))
                .collect::<Vec<_>>()
        }
    })
    .to_string()
}

/// 一份只提供外观的清单。
pub(crate) fn appearance_manifest(id: &str) -> String {
    json!({
        "id": id,
        "name": "演示",
        "version": "1.0.0",
        "api": 4,
        "wasm": "extension.wasm",
        "needs": ["notify"],
        "appearance": true
    })
    .to_string()
}

/// 一份没有任何入口的清单。
pub(crate) fn plain_manifest(id: &str) -> String {
    json!({
        "id": id,
        "name": "演示",
        "version": "1.0.0",
        "api": 4,
        "wasm": "extension.wasm"
    })
    .to_string()
}

/// 读环境变量指向的组件产物;缺失或读不到就返回 `None`(跳过)。
fn component_bytes(var: &str) -> Option<Vec<u8>> {
    let path = std::env::var(var).ok()?;
    std::fs::read(path).ok()
}

/// 测试客人(变体 A):命令 `run`/`echo` 回显参数。
pub(crate) fn fixture() -> Option<Vec<u8>> {
    component_bytes("LUEYING_FIXTURE_WASM")
}

/// 测试客人变体 B:回显带 `[b]` 前缀,热重载与合并顺序用。
pub(crate) fn fixture_b() -> Option<Vec<u8>> {
    component_bytes("LUEYING_FIXTURE_B_WASM")
}

/// JS 工具链(componentize-qjs)编出的组件客人,验证非 Rust 路径。
pub(crate) fn js_fixture() -> Option<Vec<u8>> {
    component_bytes("LUEYING_JS_FIXTURE_WASM")
}

/// 需要测试客人的测试:拿到产物或跳过。
/// `None` 分支返回 `Default::default()`:测试函数是 `()`,e2e 的 run 是失败数 0。
macro_rules! fixture_or_skip {
    ($loader:expr, $what:literal) => {
        match $loader {
            Some(bytes) => bytes,
            None => {
                eprintln!("跳过:{}(没有组件测试客人产物)", $what);
                return ::std::default::Default::default();
            }
        }
    };
}

pub(crate) use fixture_or_skip;

/// 死循环命令客人:命令入口永不返回,init/外观正常。
///
/// `fixtures/*.wasm` 是内联组件 WAT 用 wasmtime 的 `wat` 解析器编出的
/// 二进制;测试只读产物,运行时不再解析文本。
pub(crate) fn spinning_guest() -> &'static [u8] {
    include_bytes!("fixtures/spinning.wasm")
}

/// [`spinning_guest`] 的字节变体;热重载测试用不同模块。
pub(crate) fn spinning_guest_b() -> &'static [u8] {
    include_bytes!("fixtures/spinning_b.wasm")
}

/// 调 `notify.show` 的组件:服务失败时 guest 仍按开关返回 Ok 或自己的 Err。
///
/// `*_ERR` 为 true 时该入口返回 `Err("guest")`,验证 guest 错误优先于
/// 失败槽里的服务错误。
pub(crate) fn notify_guest(
    init_err: bool,
    command_err: bool,
    appearance_err: bool,
) -> &'static [u8] {
    match (init_err, command_err, appearance_err) {
        (false, false, false) => include_bytes!("fixtures/notify_ok.wasm"),
        (false, true, true) => include_bytes!("fixtures/notify_guest_err.wasm"),
        (true, false, false) => include_bytes!("fixtures/notify_init_err.wasm"),
        other => panic!("没有预编好的组合: {other:?}"),
    }
}
