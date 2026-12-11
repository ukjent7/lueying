//! 扩展私有存储的内存缓存与原子落盘。
//!
//! 每个扩展一个 JSON 文件,内容在内存里保留一份;读路径直接命中缓存,写路径
//! 更新缓存后原子替换磁盘文件。外部改动(用户/工具直接改文件)用文件签名
//! (修改时间 + 长度)识别并重新加载,缓存不会比磁盘旧。
//!
//! 服务提供者在 `services/store.rs`;本模块不碰 Win32,Linux 上可单测缓存
//! 一致性。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::{Map, Value};

/// 单个值的上限;扩展存的是设置与缓存,不该把用户磁盘当数据库。
pub(crate) const STORE_VALUE_LIMIT: usize = 64 * 1024;
/// 每个扩展整份存储的上限。
pub(crate) const STORE_FILE_LIMIT: usize = 256 * 1024;

/// 文件签名:修改时间与长度。缺文件是 `None`。
type Signature = Option<(Option<SystemTime>, u64)>;

#[derive(Default)]
struct Cache {
    loaded: bool,
    signature: Signature,
    values: Map<String, Value>,
}

/// 每个扩展一份内存映射;所有扩展共用一个表。
pub(crate) struct ExtensionStore {
    root: PathBuf,
    entries: Mutex<HashMap<String, Cache>>,
    /// 真正读盘的次数;测试用它证明重复读命中缓存。
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
}

impl ExtensionStore {
    /// 存储根目录由调用方给出(生产是 `Paths::ext_data`)。
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            entries: Mutex::new(HashMap::new()),
            #[cfg(test)]
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 读一个键;键不存在返回 `None`。
    pub(crate) fn get(&self, ext: &str, key: &str) -> Option<String> {
        self.with_values(ext, |values| {
            values.get(key).and_then(Value::as_str).map(str::to_string)
        })
    }

    /// 写一个键并原子落盘;失败时缓存回滚,磁盘保持旧内容。
    pub(crate) fn set(&self, ext: &str, key: &str, value: &str) -> Result<(), String> {
        if value.len() > STORE_VALUE_LIMIT {
            return Err(format!("存储值超过 {STORE_VALUE_LIMIT} 字节"));
        }
        self.mutate(ext, key, |values| {
            values.insert(key.to_string(), Value::String(value.to_string()))
        })
    }

    /// 删一个键并原子落盘。
    pub(crate) fn remove(&self, ext: &str, key: &str) -> Result<(), String> {
        self.mutate(ext, key, |values| values.remove(key))
    }

    /// 列出全部键(JSON 对象顺序)。
    pub(crate) fn list(&self, ext: &str) -> Vec<String> {
        self.with_values(ext, |values| values.keys().cloned().collect())
    }

    /// 拿锁、刷新缓存、读一次。
    fn with_values<T>(&self, ext: &str, read: impl FnOnce(&Map<String, Value>) -> T) -> T {
        let path = self.path(ext);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = entries.entry(ext.to_string()).or_default();
        self.refresh(cache, &path);
        read(&cache.values)
    }

    /// 修改缓存并落盘;落盘失败时把这次改动回滚成修改前的值。
    fn mutate(
        &self,
        ext: &str,
        key: &str,
        change: impl FnOnce(&mut Map<String, Value>) -> Option<Value>,
    ) -> Result<(), String> {
        let path = self.path(ext);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = entries.entry(ext.to_string()).or_default();
        self.refresh(cache, &path);
        let previous = change(&mut cache.values);
        if let Err(error) = self.save(&path, &cache.values) {
            restore(&mut cache.values, key, previous);
            return Err(error);
        }
        cache.signature = signature(&path);
        Ok(())
    }

    fn path(&self, ext: &str) -> PathBuf {
        self.root.join(format!("{ext}.json"))
    }

    /// 文件签名变了才重读;没变就复用内存里的映射。
    fn refresh(&self, cache: &mut Cache, path: &Path) {
        let current = signature(path);
        if cache.loaded && cache.signature == current {
            return;
        }
        cache.values = self.read_values(path);
        cache.signature = current;
        cache.loaded = true;
    }

    fn read_values(&self, path: &Path) -> Map<String, Value> {
        #[cfg(test)]
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// 先写临时文件再改名:崩溃或断电不会留下半份 JSON。
    fn save(&self, path: &Path, values: &Map<String, Value>) -> Result<(), String> {
        let Some(dir) = path.parent() else {
            return Err("扩展存储路径没有父目录".to_string());
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("创建扩展存储目录: {e}"))?;
        let text = serde_json::to_vec(values).map_err(|e| format!("序列化扩展存储: {e}"))?;
        if text.len() > STORE_FILE_LIMIT {
            return Err(format!("扩展存储超过 {STORE_FILE_LIMIT} 字节"));
        }
        let tmp = path.with_extension("json.tmp");
        let mut file = std::fs::File::create(&tmp).map_err(|e| format!("创建扩展存储: {e}"))?;
        std::io::Write::write_all(&mut file, &text).map_err(|e| format!("写扩展存储: {e}"))?;
        file.sync_all().map_err(|e| format!("同步扩展存储: {e}"))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换扩展存储: {e}"))
    }

    #[cfg(test)]
    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn signature(path: &Path) -> Signature {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.modified().ok(), meta.len()))
}

/// 回滚失败时把键恢复成修改前的值。
fn restore(values: &mut Map<String, Value>, key: &str, previous: Option<Value>) {
    match previous {
        Some(value) => {
            values.insert(key.to_string(), value);
        }
        None => {
            values.remove(key);
        }
    }
}

#[cfg(test)]
mod tests;
