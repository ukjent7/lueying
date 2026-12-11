use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::host::Registry;

use super::*;
use crate::host::test_guest::{
    self, FIXTURE_ACCENT, FIXTURE_B_ACCENT, Temp, WAIT, load_pack, write_command_pack,
};

#[test]
fn loads_and_runs() {
    let temp = Temp::new("run");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "命令包");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let mut pack = load_pack(&dir);
    assert_eq!(pack.manifest().id, "demo");
    assert_eq!(pack.invoke_wait("run", "ping", WAIT), Ok("ping".into()));
    assert_eq!(pack.pending(), 0);
    assert!(pack.last_error().is_none());
}

#[test]
fn rejects_undeclared_command() {
    let temp = Temp::new("undeclared");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "未声明命令");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let mut pack = load_pack(&dir);
    let error = pack.invoke_wait("other", "{}", WAIT).unwrap_err();
    assert!(error.contains("没有声明"), "{error}");
}

#[test]
fn dispatches_appearance() {
    let temp = Temp::new("appearance");
    let dir = temp.pack("demo");
    test_guest::write_pack(
        &dir,
        &test_guest::appearance_manifest("demo"),
        test_guest::fixture_or_skip!(test_guest::fixture(), "外观包"),
    );
    let mut pack = load_pack(&dir);
    let patch = pack.dispatch(&SceneIn::default()).expect("有补丁");
    assert_eq!(patch.accent, Some(FIXTURE_ACCENT));
}

#[test]
fn private_scene_is_delivered_when_routed() {
    let temp = Temp::new("private");
    let dir = temp.pack("demo");
    test_guest::write_pack(
        &dir,
        &test_guest::appearance_manifest("demo"),
        test_guest::fixture_or_skip!(test_guest::fixture(), "隐私场景"),
    );
    let mut pack = load_pack(&dir);
    let scene = SceneIn {
        private: true,
        ..SceneIn::default()
    };
    assert!(
        pack.dispatch(&scene).is_some(),
        "私密场景由服务端过滤后送达"
    );
    assert!(pack.last_error().is_none());
}

#[test]
fn hot_reload_swaps_wasm() {
    let temp = Temp::new("reload");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "热重载");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let mut pack = load_pack(&dir);
    assert_eq!(pack.poll(), Poll::Unchanged);
    std::fs::write(
        dir.join("extension.wasm"),
        test_guest::fixture_or_skip!(test_guest::fixture_b(), "热重载变体"),
    )
    .expect("写新模块");
    assert_eq!(pack.poll(), Poll::Reloaded);
    assert_eq!(pack.invoke_wait("run", "ping", WAIT), Ok("[b]ping".into()));
}

#[test]
fn gate_denial_blocks_load() {
    let temp = Temp::new("gate-load");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "同意门禁");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let gate: ConsentGate = Arc::new(|_, _| Err("未同意".into()));
    let error = Pack::load_with_gate(&dir, Arc::new(Registry::new()), Some(gate))
        .err()
        .expect("应当拒绝");
    assert!(error.contains("未同意"), "{error}");
}

#[test]
fn gate_denial_keeps_previous_version() {
    let temp = Temp::new("gate-reload");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "拒绝更新保留旧版");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let allowed = Arc::new(AtomicBool::new(true));
    let gate: ConsentGate = {
        let allowed = Arc::clone(&allowed);
        Arc::new(move |_, _| {
            if allowed.load(Ordering::Relaxed) {
                Ok(())
            } else {
                Err("未同意".into())
            }
        })
    };
    let mut pack =
        Pack::load_with_gate(&dir, Arc::new(Registry::new()), Some(gate)).expect("首次加载");
    allowed.store(false, Ordering::Relaxed);
    std::fs::write(dir.join("extension.wasm"), b"not wasm at all").expect("写新模块");
    assert!(matches!(pack.poll(), Poll::Failed(_)));
    assert_eq!(pack.invoke_wait("run", "ping", WAIT), Ok("ping".into()));
}

#[test]
fn removed_manifest_reports_removed() {
    let temp = Temp::new("removed");
    let wasm = test_guest::fixture_or_skip!(test_guest::fixture(), "清单删除");
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", &wasm);
    let mut pack = load_pack(&dir);
    std::fs::remove_file(dir.join("manifest.json")).expect("删清单");
    assert_eq!(pack.poll(), Poll::Removed);
}

#[test]
fn rejects_missing_wasm() {
    let temp = Temp::new("missing-wasm");
    let dir = temp.pack("demo");
    std::fs::create_dir_all(&dir).expect("建包目录");
    std::fs::write(
        dir.join("manifest.json"),
        test_guest::command_manifest("demo", &[("run", "运行")]),
    )
    .expect("写清单");
    assert!(Pack::load(&dir).is_err());
}

/// 合并顺序的另一半:变体 B 的主题色与 A 不同,后到者覆盖。
#[test]
fn variant_b_appearance_differs() {
    let temp = Temp::new("variant-b");
    let dir = temp.pack("demo");
    test_guest::write_pack(
        &dir,
        &test_guest::appearance_manifest("demo"),
        test_guest::fixture_or_skip!(test_guest::fixture_b(), "外观变体"),
    );
    let mut pack = load_pack(&dir);
    let patch = pack.dispatch(&SceneIn::default()).expect("有补丁");
    assert_eq!(patch.accent, Some(FIXTURE_B_ACCENT));
}

/// 元数据指纹热路径:未变的轮询不读文件;改模块或清单后立即重载。
#[test]
fn unchanged_polls_skip_reads_and_changes_reload_immediately() {
    use std::fs::File;
    use std::time::{Duration, SystemTime};

    fn touch(path: &std::path::Path) {
        let file = File::options().write(true).open(path).expect("打开文件");
        file.set_modified(SystemTime::now() + Duration::from_secs(1))
            .expect("改 mtime");
    }

    let temp = Temp::new("stamp");
    let wasm = test_guest::spinning_guest();
    let dir = temp.pack("demo");
    write_command_pack(&dir, "demo", wasm);
    let mut pack = load_pack(&dir);

    assert_eq!(pack.poll(), Poll::Unchanged);
    assert_eq!(pack.reads, 0, "未变的轮询不应读文件");
    assert_eq!(pack.poll(), Poll::Unchanged);
    assert_eq!(pack.reads, 0, "连续未变也不应读文件");

    // 只换模块内容,清单不动:必须马上重载。
    let wasm_path = dir.join("extension.wasm");
    std::fs::write(&wasm_path, test_guest::spinning_guest_b()).expect("写新模块");
    touch(&wasm_path);
    assert_eq!(pack.poll(), Poll::Reloaded);
    assert!(pack.reads > 0, "变了就要读模块");
    let after_reload = pack.reads;
    assert_eq!(pack.poll(), Poll::Unchanged);
    assert_eq!(pack.reads, after_reload, "重载后未变也不应再读");

    // 只换清单:新命令立刻出现在 pack.manifest() 里。
    let manifest_path = dir.join("manifest.json");
    std::fs::write(
        &manifest_path,
        test_guest::command_manifest("demo", &[("run", "运行"), ("other", "另一条")]),
    )
    .expect("写新清单");
    touch(&manifest_path);
    assert_eq!(pack.poll(), Poll::Reloaded);
    assert_eq!(pack.commands().len(), 2);
    assert!(pack.commands().iter().any(|command| command.id == "other"));
}
