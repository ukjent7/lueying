//! 存储缓存的一致性:重复读命中缓存、外部改写被识别、失败回滚、随机操作对齐磁盘。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value};

use super::*;

fn temp_store(tag: &str) -> (ExtensionStore, PathBuf) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "lueying-store-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    (ExtensionStore::new(root.clone()), root)
}

fn disk_values(root: &Path, ext: &str) -> Map<String, Value> {
    let bytes = std::fs::read(root.join(format!("{ext}.json"))).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn round_trips_and_leaves_no_temp_file() {
    let (store, root) = temp_store("round-trip");
    assert_eq!(store.get("demo.ext", "key"), None);
    store.set("demo.ext", "key", "值").unwrap();
    assert_eq!(store.get("demo.ext", "key").as_deref(), Some("值"));
    assert_eq!(store.list("demo.ext"), vec!["key".to_string()]);
    store.remove("demo.ext", "key").unwrap();
    assert_eq!(store.get("demo.ext", "key"), None);
    assert!(store.list("demo.ext").is_empty());
    let tmp: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(tmp.is_empty(), "落盘后留下临时文件");
}

#[test]
fn repeated_reads_hit_the_cache() {
    let (store, _root) = temp_store("cache-hit");
    store.set("demo.ext", "a", "1").unwrap();
    let reads = store.reads();
    for _ in 0..100 {
        assert_eq!(store.get("demo.ext", "a").as_deref(), Some("1"));
        assert_eq!(store.list("demo.ext"), vec!["a".to_string()]);
    }
    assert_eq!(store.reads(), reads, "重复读不应该再解析整个文件");
}

#[test]
fn external_rewrite_invalidates_cache() {
    let (store, root) = temp_store("external-rewrite");
    store.set("demo.ext", "a", "1").unwrap();
    std::fs::write(
        root.join("demo.ext.json"),
        br#"{"a":"2","b":"external-value"}"#,
    )
    .unwrap();
    assert_eq!(store.get("demo.ext", "a").as_deref(), Some("2"));
    assert_eq!(
        store.get("demo.ext", "b").as_deref(),
        Some("external-value")
    );
    std::fs::remove_file(root.join("demo.ext.json")).unwrap();
    assert_eq!(store.get("demo.ext", "a"), None);
    assert!(store.list("demo.ext").is_empty());
}

#[test]
fn failed_value_limit_keeps_cache_and_disk_unchanged() {
    let (store, root) = temp_store("value-limit");
    store.set("demo.ext", "keep", "旧值").unwrap();
    let before = disk_values(&root, "demo.ext");
    let huge = "x".repeat(STORE_VALUE_LIMIT + 1);
    assert!(store.set("demo.ext", "huge", &huge).is_err());
    assert_eq!(store.get("demo.ext", "keep").as_deref(), Some("旧值"));
    assert_eq!(store.get("demo.ext", "huge"), None);
    assert_eq!(disk_values(&root, "demo.ext"), before);
}

#[test]
fn failed_file_limit_rolls_back_cache() {
    let (store, root) = temp_store("file-limit");
    let value = "y".repeat(60 * 1024);
    for index in 0..4 {
        store.set("demo.ext", &format!("k{index}"), &value).unwrap();
    }
    let before = disk_values(&root, "demo.ext");
    assert!(store.set("demo.ext", "k4", &value).is_err());
    assert_eq!(store.get("demo.ext", "k4"), None);
    assert_eq!(store.get("demo.ext", "k0").as_deref(), Some(value.as_str()));
    assert_eq!(disk_values(&root, "demo.ext"), before);
}

#[test]
fn concurrent_writers_keep_all_keys() {
    let (store, root) = temp_store("concurrent");
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let store = &store;
            scope.spawn(move || {
                for index in 0..10 {
                    store
                        .set("demo.ext", &format!("w{writer}k{index}"), "v")
                        .unwrap();
                }
            });
        }
    });
    assert_eq!(store.list("demo.ext").len(), 40);
    assert_eq!(disk_values(&root, "demo.ext").len(), 40);
}

fn next(seed: &mut u64) -> u64 {
    // xorshift64*:确定性,不引测试依赖。
    *seed ^= *seed >> 12;
    *seed ^= *seed << 25;
    *seed ^= *seed >> 27;
    seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// 随机 set/remove/外部改写后,缓存、磁盘与参考模型三方一致。
#[test]
fn cache_matches_model_and_disk_after_random_operations() {
    let (store, root) = temp_store("model");
    let mut model: BTreeMap<String, String> = BTreeMap::new();
    let mut seed = 0x1234_5678_9abc_def0_u64;

    for step in 0..300 {
        let roll = next(&mut seed);
        let key = format!("k{}", roll % 6);
        match roll % 10 {
            0..=4 => {
                let value = format!("v{step}-{}", "x".repeat((roll as usize) % 9));
                store.set("demo.ext", &key, &value).unwrap();
                model.insert(key, value);
            }
            5..=6 => {
                store.remove("demo.ext", &key).unwrap();
                model.remove(&key);
            }
            7 => {
                // 外部改写:长度随 step 变化,签名必然更新。
                let disk: Map<String, Value> = model
                    .iter()
                    .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                    .collect();
                std::fs::write(
                    root.join("demo.ext.json"),
                    serde_json::to_vec(&disk).unwrap(),
                )
                .unwrap();
            }
            _ => {}
        }

        for index in 0..8 {
            let key = format!("k{index}");
            assert_eq!(
                store.get("demo.ext", &key),
                model.get(&key).cloned(),
                "第 {step} 步 {key} 缓存与模型不一致"
            );
        }
        let mut listed = store.list("demo.ext");
        listed.sort();
        let mut wanted: Vec<String> = model.keys().cloned().collect();
        wanted.sort();
        assert_eq!(listed, wanted, "第 {step} 步键列表与模型不一致");

        let disk = disk_values(&root, "demo.ext");
        let disk: BTreeMap<String, String> = disk
            .into_iter()
            .map(|(key, value)| (key, value.as_str().unwrap().to_string()))
            .collect();
        assert_eq!(disk, model, "第 {step} 步磁盘与模型不一致");
    }
}
