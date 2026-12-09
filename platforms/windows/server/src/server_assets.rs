//! 单实例守卫与 exe 同目录数据装载:重排模型、主词典与主 gram。
//!
//! 纯装载逻辑,不碰共享状态;进程启动与配置切换都走这一组。

use super::*;

/// 当前会话的单实例锁;返回的句柄要活到进程结束。
pub(super) fn single_instance() -> Option<HANDLE> {
    let pipe = pipe_name();
    let short = pipe.trim_start_matches(r"\\.\pipe\");
    let name = HSTRING::from(format!("Local\\{short}"));
    let handle = unsafe { CreateMutexW(None, true, &name) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(handle)
}

/// exe 同目录的数据文件(main.pyd / collocation.bin / rerank-*.*)。
pub(super) fn dict_path(name: &str) -> Option<std::path::PathBuf> {
    let mut path = std::env::current_exe().ok()?;
    path.set_file_name(name);
    path.exists().then_some(path)
}

fn model_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = config::models_dir() {
        dirs.push(dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    dirs
}

/// 一体化零停顿引擎的同步档模型文件名(发行包与 exe 同目录捆绑)。
pub(crate) const UNIFIED_MODEL: &str = "rerank-unified.safetensors";
/// 一体化零停顿引擎的 34 维决策头文件名。
pub(crate) const UNIFIED_HEAD: &str = "rerank-head.safetensors";

/// 在模型目录(`models_dir` 与 exe 同目录)里找一体化模型并加载。
pub(crate) fn load_unified_model() -> Option<Model> {
    for dir in model_dirs() {
        let path = dir.join(UNIFIED_MODEL);
        if !path.is_file() {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                println!("一体化重排模型不可读: {error}");
                continue;
            }
        };
        match Model::load(&bytes) {
            Ok(model) => {
                println!("一体化重排模型 ← {}", path.display());
                return Some(model);
            }
            Err(error) => println!("一体化重排模型不可用: {error}"),
        }
    }
    None
}

/// 在模型目录里找一体化决策头;缺失时引擎退化为纯 LM 重排,仍可运行。
pub(crate) fn load_decision_head() -> Option<std::sync::Arc<lueying_rerank::decision::DecisionHead>>
{
    for dir in model_dirs() {
        let path = dir.join(UNIFIED_HEAD);
        if !path.is_file() {
            continue;
        }
        match lueying_rerank::decision::DecisionHead::load_file(&path) {
            Ok(head) => {
                println!("一体化决策头 ← {}", path.display());
                return Some(std::sync::Arc::new(head));
            }
            Err(error) => println!("一体化决策头不可用: {error}"),
        }
    }
    None
}

pub(crate) fn model_exists(stem: &str) -> bool {
    model_dirs().iter().any(|dir| {
        dir.join(format!("{stem}.packed.safetensors")).is_file()
            || [".ort", ".model.json", ".vocab.json"]
                .iter()
                .all(|suffix| dir.join(format!("{stem}{suffix}")).is_file())
    })
}

pub(crate) fn load_model(stem: &str) -> Option<Model> {
    for dir in model_dirs() {
        let packed = dir.join(format!("{stem}.packed.safetensors"));
        if packed.is_file() {
            match Model::load_packed_file(&packed) {
                Ok(model) => {
                    println!("重排模型 {stem} mmap ← {}", packed.display());
                    return Some(model);
                }
                Err(error) => println!("重排模型 {stem} 预打包文件不可用: {error}"),
            }
        }
        if !dir.join(format!("{stem}.ort")).is_file() {
            continue;
        }
        match Model::load_keystroke_dir(&dir, stem) {
            Ok(model) => {
                println!("重排模型 {stem} ← {}", dir.display());
                return Some(model);
            }
            Err(e) => println!("重排模型 {stem} 不可用: {e}"),
        }
    }
    None
}

pub(super) fn load_dict(path: std::path::PathBuf) -> Option<Dictionary> {
    match Dictionary::from_path(&path) {
        Ok((d, 0)) if !d.is_empty() => {
            println!("词典 {} 条 ← {}", d.len(), path.display());
            Some(d)
        }
        Ok((_, bad)) => {
            println!("{} 有 {bad} 处问题,跳过", path.display());
            None
        }
        Err(e) => {
            println!("{} 加载失败: {e}", path.display());
            None
        }
    }
}
