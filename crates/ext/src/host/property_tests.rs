//! 跨组件边界的历史 bug 属性测试。
//!
//! - `3e23e19b`:服务失败不能被 guest 的 `Ok(())` 吞掉,`init`/`command`/
//!   `appearance` 走同一条结算路径;guest 自己的错误优先,失败槽不跨调用。
//! - epoch 预算:死循环客人必须在有限时间内被 trap,worker 卸载不能永久挂住。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::host::worker::Worker;
use crate::host::{Registry, SceneIn};
use crate::test_support::Rng;

use super::component::settle;
use crate::host::test_guest::{self, WAIT, manifest};

/// 可切换成功/失败的 notify 提供者;用来验证失败槽不跨调用。
struct Toggle {
    ok: AtomicBool,
}

impl Toggle {
    fn new(ok: bool) -> Arc<Self> {
        Arc::new(Self {
            ok: AtomicBool::new(ok),
        })
    }

    fn set(&self, ok: bool) {
        self.ok.store(ok, Ordering::Relaxed);
    }
}

impl crate::host::Provider for Toggle {
    fn call(
        &self,
        _caller: &str,
        _method: &str,
        _args: &str,
        done: crate::host::Done,
    ) -> Result<(), String> {
        if self.ok.load(Ordering::Relaxed) {
            done.complete(Ok("{}".into()));
        } else {
            done.complete(Err("provider-fail".into()));
        }
        Ok(())
    }
}

fn registry_with(provider: Arc<Toggle>) -> Arc<Registry> {
    let registry = Arc::new(Registry::new());
    registry.set(crate::host::Service::Notify, provider);
    registry
}

fn spawn_with(wasm: &[u8], registry: Arc<Registry>) -> Result<Worker, String> {
    Worker::spawn(
        wasm.to_vec(),
        manifest("guest", false, &[("run", "运行")]),
        registry,
    )
}

#[test]
fn settle_prefers_guest_error_and_never_poisons() {
    for seed in 0..64 {
        let mut rng = Rng::new(seed);
        for _ in 0..100 {
            let value = rng.ascii(12);
            let failure = rng.ascii(12);
            let guest_error = rng.bool();
            let has_failure = rng.bool();
            let result = if guest_error {
                Err(guest_error_text(&mut rng))
            } else {
                Ok(value.clone())
            };
            let slot = has_failure.then(|| failure.clone());
            let got = settle(result.clone(), slot.clone());
            match (result, slot) {
                (Err(error), _) => assert_eq!(got, Err(error)),
                (Ok(_), Some(failure)) => assert_eq!(got, Err(failure)),
                (Ok(value), None) => assert_eq!(got, Ok(value)),
            }
        }
    }
}

fn guest_error_text(rng: &mut Rng) -> String {
    format!("guest-{}", rng.next())
}

#[test]
fn provider_failure_fails_init() {
    // init 里调 notify,没有提供者;guest 仍返回 Ok,宿主必须判 init 失败。
    let wasm = test_guest::notify_guest(false, false, false);
    let error = spawn_with(wasm, Arc::new(Registry::new()))
        .err()
        .expect("init 应失败");
    assert!(error.contains("没有提供者"), "{error}");
    assert!(error.contains("notify"), "{error}");
}

#[test]
fn provider_failure_fails_command_and_appearance_without_poisoning() {
    let wasm = test_guest::notify_guest(false, false, false);
    let provider = Toggle::new(true);
    let worker = spawn_with(wasm, registry_with(Arc::clone(&provider))).expect("init 应成功");

    provider.set(false);
    let error = worker.command_wait("run", "{}", WAIT).unwrap_err();
    assert!(error.contains("provider-fail"), "{error}");
    let error = worker
        .appearance(&SceneIn::default(), Instant::now() + WAIT)
        .expect("没被跳过")
        .expect_err("外观也应失败");
    assert!(error.contains("provider-fail"), "{error}");

    // 提供者恢复后下一次调用必须干净:失败槽不能跨调用残留。
    provider.set(true);
    assert!(worker.command_wait("run", "{}", WAIT).is_ok());
    assert_eq!(
        worker
            .appearance(&SceneIn::default(), Instant::now() + WAIT)
            .expect("没被跳过"),
        Ok(None)
    );

    // 反复切换,每次结算后都从干净状态开始。
    for round in 0..16 {
        provider.set(round % 2 == 1);
        let command = worker.command_wait("run", "{}", WAIT);
        let appearance = worker
            .appearance(&SceneIn::default(), Instant::now() + WAIT)
            .expect("没被跳过");
        if round % 2 == 1 {
            assert!(command.is_ok());
            assert_eq!(appearance, Ok(None));
        } else {
            assert!(command.is_err());
            assert!(appearance.is_err());
        }
    }
}

#[test]
fn guest_error_takes_precedence_over_provider_failure() {
    let wasm = test_guest::notify_guest(false, true, true);
    let provider = Toggle::new(true);
    let worker = spawn_with(wasm, registry_with(Arc::clone(&provider))).expect("init 应成功");
    provider.set(false);

    let command = worker.command_wait("run", "{}", WAIT).unwrap_err();
    assert!(command.contains("guest"), "{command}");
    assert!(!command.contains("provider-fail"), "{command}");

    let appearance = worker
        .appearance(&SceneIn::default(), Instant::now() + WAIT)
        .expect("没被跳过")
        .unwrap_err();
    assert!(appearance.contains("guest"), "{appearance}");
    assert!(!appearance.contains("provider-fail"), "{appearance}");

    // init 自己返回 Err 时同理:服务失败被结算掉,但 guest 错误优先。
    let wasm = test_guest::notify_guest(true, false, false);
    let error = spawn_with(wasm, Arc::new(Registry::new()))
        .err()
        .expect("init 应失败");
    assert!(error.contains("guest"), "{error}");
    assert!(!error.contains("provider-fail"), "{error}");
}

/// 死循环客人:命令永不返回,init/外观正常。
///
/// 主程序的 worker 在命令 deadline 与卸载取消时都递增 epoch,两次都要在
/// 有限时间内把 guest trap 掉,不能永久占住 worker 线程。
#[test]
fn infinite_guest_is_terminated_within_the_deadline() {
    let wasm = test_guest::spinning_guest();
    let worker = spawn_with(wasm, Arc::new(Registry::new())).expect("启动客人");
    let started = Instant::now();
    let error = worker
        .command_wait("run", "{}", Duration::from_millis(150))
        .expect_err("死循环必须在预算内被 trap");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "用了 {elapsed:?}: {error}"
    );
    assert!(!error.is_empty());
}

#[test]
fn dropping_a_spinning_worker_is_bounded() {
    let wasm = test_guest::spinning_guest();
    let worker = spawn_with(wasm, Arc::new(Registry::new())).expect("启动客人");
    worker.command("run", "{}").expect("提交命令");
    std::thread::sleep(Duration::from_millis(20));
    let started = Instant::now();
    drop(worker);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "卸载用了 {elapsed:?}");
}
