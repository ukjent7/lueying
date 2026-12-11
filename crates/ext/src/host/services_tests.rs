//! 服务缝的回归网:IDL 与方法白名单一致、阻塞调用、隐私门禁与取消。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::manifest::Service;

use super::{Done, Provider, Registry, WIT, methods};

const WAIT: Duration = Duration::from_secs(2);

/// 把结果原样回传的假提供者;记录收到的调用供断言。
struct Fake {
    ok: bool,
    payload: String,
    seen: std::sync::Mutex<Vec<(String, String)>>,
}

impl Provider for Fake {
    fn call(&self, _caller: &str, method: &str, args: &str, done: Done) -> Result<(), String> {
        self.seen
            .lock()
            .unwrap()
            .push((method.to_string(), args.to_string()));
        let result = if self.ok {
            Ok(self.payload.clone())
        } else {
            Err(self.payload.clone())
        };
        done.complete(result);
        Ok(())
    }
}

fn fake(ok: bool, payload: &str) -> Arc<Fake> {
    Arc::new(Fake {
        ok,
        payload: payload.to_string(),
        seen: std::sync::Mutex::new(Vec::new()),
    })
}

/// IDL 里每个开放方法都得有 `名字: func` 一行;改白名单忘了改 IDL 就红。
#[test]
fn wit_lists_every_open_method() {
    for service in Service::ALL {
        for method in methods(service) {
            assert!(
                WIT.contains(&format!("{method}: func")),
                "lueying.wit 缺 {} 的方法 {method}",
                service.key()
            );
        }
    }
}

#[test]
fn call_rejects_unknown_service_and_method() {
    let registry = Registry::new();
    assert!(
        registry
            .call("", "shot", "shot", "", WAIT)
            .err()
            .unwrap()
            .contains("未知服务")
    );
    assert!(
        registry
            .call("", "capture", "record", "", WAIT)
            .err()
            .unwrap()
            .contains("没有方法")
    );
    assert!(
        registry
            .call("", "store", "post", "", WAIT)
            .err()
            .unwrap()
            .contains("没有方法")
    );
}

#[test]
fn call_without_provider_is_rejected() {
    let registry = Registry::new();
    assert!(
        registry
            .call("", "capture", "shot", "", WAIT)
            .err()
            .unwrap()
            .contains("没有提供者")
    );
}

#[test]
fn provider_receives_method_and_result_reaches_caller() {
    let registry = Registry::new();
    let provider = fake(
        true,
        r#"{"file":"C:\\tmp\\shot.bmp","width":800,"height":200}"#,
    );
    registry.set(Service::Capture, provider.clone());
    assert!(registry.has(Service::Capture));
    let result = registry
        .call("", "capture", "shot", r#"{"region":null}"#, WAIT)
        .unwrap();
    assert_eq!(
        provider
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(method, args)| (method.as_str(), args.as_str()))
            .collect::<Vec<_>>(),
        vec![("shot", r#"{"region":null}"#)]
    );
    assert_eq!(
        result,
        r#"{"file":"C:\\tmp\\shot.bmp","width":800,"height":200}"#
    );
}

#[test]
fn provider_error_reaches_caller() {
    let registry = Registry::new();
    registry.set(Service::Hotkey, fake(false, "热键已注册: paste"));
    let error = registry
        .call("", "hotkey", "register", r#"{"id":"paste"}"#, WAIT)
        .unwrap_err();
    assert_eq!(error, "热键已注册: paste");
}

/// 完成可以来自任意线程;调用方阻塞等到结果。
#[test]
fn completion_from_another_thread() {
    let registry = Registry::new();
    struct Threaded;
    impl Provider for Threaded {
        fn call(
            &self,
            _caller: &str,
            _method: &str,
            _args: &str,
            done: Done,
        ) -> Result<(), String> {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                done.complete(Ok(r#"{"delivered":true}"#.to_string()));
            });
            Ok(())
        }
    }
    registry.set(Service::Output, Arc::new(Threaded));
    let result = registry
        .call("", "output", "deliver", r#"{"text":"你好"}"#, WAIT)
        .unwrap();
    assert_eq!(result, r#"{"delivered":true}"#);
}

/// 同服务重复装是替换,后装的接活。
#[test]
fn set_replaces_provider() {
    let registry = Registry::new();
    registry.set(Service::Ocr, fake(true, r#"{"text":"一"}"#));
    registry.set(Service::Ocr, fake(true, r#"{"text":"二"}"#));
    let result = registry
        .call("", "ocr", "recognize", r#"{"file":"a"}"#, WAIT)
        .unwrap();
    assert_eq!(result, r#"{"text":"二"}"#);
}

/// 隐私字段下服务调用在提供者之前就被拒绝。
#[test]
fn privacy_blocks_before_provider() {
    let registry = Registry::new();
    let provider = fake(true, "{}");
    registry.set(Service::Capture, provider.clone());
    let private = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&private);
    registry.set_privacy(Arc::new(move || flag.load(Ordering::Relaxed)));

    let error = registry
        .call("shot-ocr", "capture", "shot", "{}", WAIT)
        .unwrap_err();
    assert!(error.contains("隐私字段"));
    assert!(provider.seen.lock().unwrap().is_empty());

    private.store(false, Ordering::Relaxed);
    registry
        .call("shot-ocr", "capture", "shot", "{}", WAIT)
        .unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 1);
}

/// 提供者不回传时按超时返回,不把扩展线程永久挂住。
#[test]
fn timeout_returns_error() {
    struct Silent;
    impl Provider for Silent {
        fn call(
            &self,
            _caller: &str,
            _method: &str,
            _args: &str,
            _done: Done,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    let registry = Registry::new();
    registry.set(Service::Ocr, Arc::new(Silent));
    let error = registry
        .call("", "ocr", "recognize", "{}", Duration::from_millis(60))
        .unwrap_err();
    assert!(error.contains("超时"), "{error}");
}

/// 取消标志置位后调用在下一轮检查时返回。
#[test]
fn cancellation_returns_error() {
    struct Silent;
    impl Provider for Silent {
        fn call(
            &self,
            _caller: &str,
            _method: &str,
            _args: &str,
            _done: Done,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    let registry = Arc::new(Registry::new());
    registry.set(Service::Panel, Arc::new(Silent));
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_registry = Arc::clone(&registry);
    let worker_cancel = Arc::clone(&cancel);
    let handle = std::thread::spawn(move || {
        worker_registry.call_cancellable(
            "",
            "panel",
            "show",
            "{}",
            Duration::from_secs(10),
            Some(&worker_cancel),
        )
    });
    std::thread::sleep(Duration::from_millis(20));
    cancel.store(true, Ordering::Relaxed);
    let error = handle.join().unwrap().unwrap_err();
    assert!(error.contains("取消"), "{error}");
}

/// 历史 bug `43513430` 的属性网:完成句柄被丢弃、提前完成、同步失败与
/// 慢派发都不能越过 deadline。
mod deadline_properties {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::manifest::Service;
    use crate::test_support::Rng;

    use super::{Done, Provider, Registry};

    struct Dropped;

    impl Provider for Dropped {
        fn call(&self, _: &str, _: &str, _: &str, _done: Done) -> Result<(), String> {
            Ok(())
        }
    }

    struct Immediate {
        result: Result<String, String>,
    }

    impl Provider for Immediate {
        fn call(&self, _: &str, _: &str, _: &str, done: Done) -> Result<(), String> {
            done.complete(self.result.clone());
            Ok(())
        }
    }

    struct DispatchError(String);

    impl Provider for DispatchError {
        fn call(&self, _: &str, _: &str, _: &str, _done: Done) -> Result<(), String> {
            Err(self.0.clone())
        }
    }

    struct Slow {
        delay: Duration,
        result: Result<String, String>,
    }

    impl Provider for Slow {
        fn call(&self, _: &str, _: &str, _: &str, done: Done) -> Result<(), String> {
            std::thread::sleep(self.delay);
            done.complete(self.result.clone());
            Ok(())
        }
    }

    struct SlowDispatchError {
        delay: Duration,
        error: String,
    }

    impl Provider for SlowDispatchError {
        fn call(&self, _: &str, _: &str, _: &str, _done: Done) -> Result<(), String> {
            std::thread::sleep(self.delay);
            Err(self.error.clone())
        }
    }

    fn registry(provider: Arc<dyn Provider>) -> Registry {
        let registry = Registry::new();
        registry.set(Service::Ocr, provider);
        registry
    }

    #[test]
    fn dropped_completion_times_out_at_deadline() {
        for seed in 0..8 {
            let mut rng = Rng::new(seed);
            let timeout = Duration::from_millis(20 + rng.below(40) as u64);
            let started = Instant::now();
            let error = registry(Arc::new(Dropped))
                .call("", "ocr", "recognize", "{}", timeout)
                .unwrap_err();
            assert!(error.contains("超时"), "{error}");
            assert!(
                started.elapsed() >= timeout / 2,
                "提前返回: {error} after {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn early_completion_returns_exact_result() {
        for seed in 0..32 {
            let mut rng = Rng::new(seed);
            let payload = format!("结果-{}", rng.next());
            let registry = registry(Arc::new(Immediate {
                result: Ok(payload.clone()),
            }));
            assert_eq!(
                registry
                    .call("", "ocr", "recognize", "{}", Duration::from_secs(1))
                    .unwrap(),
                payload
            );
        }
    }

    #[test]
    fn immediate_error_returns_without_waiting() {
        for seed in 0..32 {
            let mut rng = Rng::new(seed);
            let payload = format!("同步失败-{}", rng.next());
            let started = Instant::now();
            let error = registry(Arc::new(DispatchError(payload.clone())))
                .call("", "ocr", "recognize", "{}", Duration::from_secs(1))
                .unwrap_err();
            assert_eq!(error, payload);
            assert!(started.elapsed() < Duration::from_millis(500));
        }
    }

    #[test]
    fn slow_dispatch_respects_deadline_captured_before_call() {
        for seed in 0..4 {
            let mut rng = Rng::new(seed);
            let timeout = Duration::from_millis(20);
            let delay = timeout + Duration::from_millis(20 + rng.below(20) as u64);
            let started = Instant::now();
            let error = registry(Arc::new(Slow {
                delay,
                result: Ok("迟到的结果".into()),
            }))
            .call("", "ocr", "recognize", "{}", timeout)
            .unwrap_err();
            assert!(error.contains("超时"), "{error}");
            assert!(
                started.elapsed() >= timeout,
                "派发耗时应计入时限: {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn slow_dispatch_error_after_deadline_reports_timeout() {
        let timeout = Duration::from_millis(20);
        let error = registry(Arc::new(SlowDispatchError {
            delay: timeout + Duration::from_millis(30),
            error: "同步失败但已经晚了".into(),
        }))
        .call("", "ocr", "recognize", "{}", timeout)
        .unwrap_err();
        assert!(error.contains("超时"), "{error}");
        assert!(!error.contains("已经晚了"), "{error}");
    }
}
