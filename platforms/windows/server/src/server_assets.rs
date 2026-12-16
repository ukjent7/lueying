//! 单实例守卫与 exe 同目录数据装载:重排模型、主词典与主 gram。
//!
//! 纯装载逻辑,不碰共享状态;进程启动与配置切换都走这一组。
//!
//! 既有探测路径不变:每个文件单独看,缺失或损坏只影响自己。正式资产清单
//! (`assets-manifest.json`)只是把同一组结果汇总上报,不改变加载顺序。

use lueying_ranking::fast_rank::TreeEnsemble;
use lueying_rerank::Model;
use lueying_server::asset_manifest::{self, ManifestStatus};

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

/// exe 同目录的数据文件(main.pyd4 / collocation.bin / rerank-*.*)。
pub(super) fn dict_path(name: &str) -> Option<std::path::PathBuf> {
    let mut path = std::env::current_exe().ok()?;
    path.set_file_name(name);
    path.exists().then_some(path)
}

fn model_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("LUEYING_MODEL_DIR") {
        dirs.push(PathBuf::from(dir));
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

/// 一级训练排序模型文件名;可选资产,自带特征表版本与 FNV-1a 校验和。
pub(crate) const RANK_FAST: &str = "rank-fast-v1.bin";
/// 融合排序模型文件名;可选资产。
pub(crate) const RANK_FUSION: &str = "rank-fusion-v1.bin";
/// 融合排序 AR 置信度校准文件名;可选资产,缺失时退回恒等校准。
pub(crate) const RANK_CALIBRATION: &str = "rank-calibration-v1.bin";
/// 双向/填空模型文件名;可选资产(见 [`load_bidirectional_model`])。
pub(crate) const RERANK_BIDIRECTIONAL: &str = "rerank-bidirectional-v1.bin";
/// 双向 Transformer 编码器文件名(Stage M1);可选资产,见
/// [`load_bidirectional_transformer`]。
pub(crate) const RERANK_BIDIRECTIONAL_TRANSFORMER: &str = "rerank-bidirectional-v1.safetensors";

/// 加载一级训练排序模型。
///
/// 缺失、截断、校验和错误或特征表版本不匹配时只打印无文本诊断并返回
/// `None`,调用方继续用确定性融合 —— 排序结果仍然是确定的、可复现的。
pub(crate) fn load_rank_fast_model() -> Option<TreeEnsemble> {
    load_ensemble(RANK_FAST)
}

/// 加载融合排序模型;与 [`load_rank_fast_model`] 同样的安全回退。
pub(crate) fn load_rank_fusion_model() -> Option<TreeEnsemble> {
    load_ensemble(RANK_FUSION)
}

/// 加载融合排序 AR 置信度校准器;缺失或损坏时安全退回恒等校准。
pub(crate) fn load_rank_calibration() -> lueying_ranking::Calibrator {
    for dir in model_dirs() {
        let path = dir.join(RANK_CALIBRATION);
        if !path.is_file() {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                println!("排序校准器 {RANK_CALIBRATION} 不可读: {error}");
                continue;
            }
        };
        match lueying_ranking::Calibrator::decode_text(&text) {
            Ok(calibrator) => {
                println!("排序校准器 ← {}", path.display());
                return calibrator;
            }
            Err(error) => {
                println!("排序校准器 {RANK_CALIBRATION} 不可用({error}),退回恒等校准");
            }
        }
    }
    lueying_ranking::Calibrator::identity()
}

/// 加载双向/填空编辑判别模型。
///
/// **只做加载校验**,默认不替换现网 AR 评分器([`crate::sync_rerank`] 仍然用
/// `NeuralScorer`):缺失、截断、校验和错误、版本不符、NaN 权重或越界桶数都只
/// 打印无文本诊断并返回 `None`,现网排序与五级降级一个比特都不变。等 T20B 的
/// 离线评测门禁(同延迟预算下显著优于 AR 对照)达标后才切生产评分器。
pub(crate) fn load_bidirectional_model()
-> Option<std::sync::Arc<lueying_rerank::BidirectionalModel>> {
    for dir in model_dirs() {
        let path = dir.join(RERANK_BIDIRECTIONAL);
        if !path.is_file() {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                println!("双向模型 {RERANK_BIDIRECTIONAL} 不可读: {error}");
                continue;
            }
        };
        match lueying_rerank::BidirectionalModel::decode(&bytes) {
            Ok(model) => {
                println!(
                    "双向模型 ← {} ({} 词条, {} 特征桶, {} 交互桶, {} 字节)",
                    path.display(),
                    model.vocabulary_len(),
                    model.feature_buckets(),
                    model.interaction_buckets(),
                    bytes.len(),
                );
                return Some(std::sync::Arc::new(model));
            }
            Err(error) => {
                println!("双向模型 {RERANK_BIDIRECTIONAL} 不可用({error}),继续使用现网 AR 评分");
            }
        }
    }
    None
}

/// 加载双向 Transformer 编码器(**只做加载校验**)。
///
/// Stage M1 上线的是文件格式与运行时,现网评分器仍然用
/// [`crate::sync_rerank`] 的 `NeuralScorer`(AR 路径),本函数只把资产读到可用
/// 状态:缺失、截断、元数据不符、几何越界、非有限权重或张量缺失都只打印无文本
/// 诊断并返回 `None`,现网排序与五级降级一个比特都不变。等 `edit-eval` 在真实
/// 词典 + 真实 AR 模型上同一 12ms 预算达标后才考虑切换。
pub(crate) fn load_bidirectional_transformer()
-> Option<std::sync::Arc<lueying_rerank::BidirectionalTransformer>> {
    for dir in model_dirs() {
        let path = dir.join(RERANK_BIDIRECTIONAL_TRANSFORMER);
        if !path.is_file() {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                println!(
                    "双向 Transformer 模型 {RERANK_BIDIRECTIONAL_TRANSFORMER} 不可读: {error}"
                );
                continue;
            }
        };
        match lueying_rerank::BidirectionalTransformer::load(&bytes) {
            Ok(model) => {
                println!(
                    "双向 Transformer 模型 ← {} ({} 层, {} 头, {} 维, {} 词条, 上界 {} 位置, {} 字节)",
                    path.display(),
                    model.config().n_layer,
                    model.config().n_head,
                    model.config().n_embd,
                    model.vocabulary_len(),
                    model.context_length(),
                    bytes.len(),
                );
                return Some(std::sync::Arc::new(model));
            }
            Err(error) => {
                println!(
                    "双向 Transformer 模型 {RERANK_BIDIRECTIONAL_TRANSFORMER} 不可用({error}),继续使用现网 AR 评分"
                );
            }
        }
    }
    None
}

fn load_ensemble(name: &str) -> Option<TreeEnsemble> {
    for dir in model_dirs() {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                println!("排序模型 {name} 不可读: {error}");
                continue;
            }
        };
        match TreeEnsemble::decode(&bytes) {
            Ok(model) => {
                println!(
                    "排序模型 ← {} ({} 棵树, {} 特征, schema {})",
                    path.display(),
                    model.trees().len(),
                    model.feature_count(),
                    model.feature_schema_version(),
                );
                return Some(model);
            }
            Err(error) => {
                println!("排序模型 {name} 不可用({error}),退回确定性融合");
            }
        }
    }
    None
}

/// 装配两级训练排序。
///
/// 一级快速排序缺失或损坏时用确定性基线;二级融合模型缺失时
/// [`RankFusion`] 的确定性回退就是生产路径(基础分 + 神经证据 + 分级长期
/// 收益),结果仍然确定可复现。
pub(crate) fn build_rank_fusion(
    fast: Option<TreeEnsemble>,
    fusion: Option<TreeEnsemble>,
    calibrator: lueying_ranking::Calibrator,
) -> lueying_ranking::RankFusion {
    let fast = fast
        .and_then(|model| lueying_ranking::FastRanker::with_model(model).ok())
        .unwrap_or_else(lueying_ranking::FastRanker::baseline);
    let Some(fusion) = fusion else {
        return lueying_ranking::RankFusion::with_fast_ranker(fast);
    };
    match lueying_ranking::RankFusion::with_model(fast.clone(), fusion, calibrator) {
        Ok(rank_fusion) => rank_fusion,
        Err(error) => {
            println!("融合排序模型不可用({error}),退回确定性融合");
            lueying_ranking::RankFusion::with_fast_ranker(fast)
        }
    }
}

/// 启动时检查同目录的 `assets-manifest.json`。
///
/// 旧发布包没有这份清单时返回 `Missing`,运行时完全按上面的逐文件探测
/// 路径工作,行为不变。
pub(crate) fn assets_manifest_status() -> ManifestStatus {
    asset_manifest::check_exe_dir().status
}

pub(super) fn load_dict(path: std::path::PathBuf) -> Option<Dictionary> {
    match Dictionary::from_pyd4_file(&path) {
        Ok(d) if !d.is_empty() => {
            println!("词典 {} 条 ← {}", d.len(), path.display());
            Some(d)
        }
        Ok(_) => {
            println!("{} 没有词条", path.display());
            None
        }
        Err(e) => {
            println!("{} 加载失败: {e}", path.display());
            None
        }
    }
}
