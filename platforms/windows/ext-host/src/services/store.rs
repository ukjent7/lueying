//! 扩展私有存储:每个扩展一个 JSON 文件,配额受限。
//!
//! 缓存与原子落盘在 [`crate::store_cache`];这里只做方法名、扩展 id 与
//! JSON 参数的校验。

use std::sync::LazyLock;

use lueying_ext::host::{Done, Provider};

use crate::store_cache::{ExtensionStore, STORE_VALUE_LIMIT};

use serde_json::json;

/// 进程级存储缓存;目录在第一次调用时才取(启动参数已装好)。
static STORE: LazyLock<ExtensionStore> =
    LazyLock::new(|| ExtensionStore::new(crate::state::paths().ext_data()));

/// 扩展私有存储:每个扩展一个 JSON 文件,调用方由 `Provider::call` 的
/// `caller` 决定,不能读写其它扩展的数据。键与扩展 id 同一套字符规则,
/// 单值上限 64 KiB,整份文件上限 256 KiB。
pub struct StoreProvider;

impl Provider for StoreProvider {
    fn call(&self, caller: &str, method: &str, args: &str, done: Done) -> Result<(), String> {
        if !lueying_ext::manifest::valid_id(caller) {
            done.complete(Err("扩展 id 不合法".to_string()));
            return Ok(());
        }
        let result = match method {
            "get" => store_get(caller, args),
            "set" => store_set(caller, args),
            "remove" => store_remove(caller, args),
            "list" => store_list(caller),
            _ => Err(format!("store 没有方法 {method:?}")),
        };
        done.complete(result);
        Ok(())
    }
}

fn store_get(ext: &str, args: &str) -> Result<String, String> {
    let key = store_key(args)?;
    let value = STORE.get(ext, &key);
    Ok(json!({ "value": value }).to_string())
}

fn store_set(ext: &str, args: &str) -> Result<String, String> {
    let parsed: serde_json::Value = serde_json::from_str(args).map_err(|e| e.to_string())?;
    let key = parsed["key"].as_str().ok_or_else(|| "缺 key".to_string())?;
    if !lueying_ext::manifest::valid_id(key) {
        return Err("存储键不合法".to_string());
    }
    let value = parsed["value"]
        .as_str()
        .ok_or_else(|| "缺 value".to_string())?;
    if value.len() > STORE_VALUE_LIMIT {
        return Err(format!("存储值超过 {STORE_VALUE_LIMIT} 字节"));
    }
    STORE.set(ext, key, value)?;
    Ok("{}".to_string())
}

fn store_remove(ext: &str, args: &str) -> Result<String, String> {
    let key = store_key(args)?;
    STORE.remove(ext, &key)?;
    Ok("{}".to_string())
}

fn store_list(ext: &str) -> Result<String, String> {
    let keys = STORE.list(ext);
    Ok(json!({ "keys": keys }).to_string())
}

fn store_key(args: &str) -> Result<String, String> {
    let parsed: serde_json::Value = serde_json::from_str(args).map_err(|e| e.to_string())?;
    let key = parsed["key"].as_str().ok_or_else(|| "缺 key".to_string())?;
    if !lueying_ext::manifest::valid_id(key) {
        return Err("存储键不合法".to_string());
    }
    Ok(key.to_string())
}
