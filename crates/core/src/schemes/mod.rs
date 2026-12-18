//! 输入方案:双拼、形码与辅助码。
//!
//! 这些方案实现 [`crate::scheme::Scheme`] 契约,由宿主按配置选择。
//! 核心解码只认全拼、简拼与全简混输,不含任何双拼或字形逻辑。
//!
//! - [`Shuangpin`]：小鹤、自然码、微软、搜狗等扩展布局。
//! - [`CodeScheme`]：五笔、仓颉等按字形取码的形码方案。
//! - [`AuxScheme`]：拼音后追加 1–2 位字形码的辅助码过滤。

pub mod aux_code;
pub mod code;
pub mod shuangpin;

use std::sync::Arc;

pub use aux_code::{AuxCode, AuxLookup, AuxScheme};
pub use code::{CodeEntry, CodeScheme, CodeTable};
pub use shuangpin::Shuangpin;

use crate::scheme::{FullPinyin, Scheme};

/// 宿主可选输入方案。`Full` 是默认值,其余为双拼或形码扩展。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchemeId {
    #[default]
    Full,
    Xiaohe,
    Ziranma,
    Mspy,
    Sogou,
}

impl SchemeId {
    pub const ALL: [Self; 5] = [
        Self::Full,
        Self::Xiaohe,
        Self::Ziranma,
        Self::Mspy,
        Self::Sogou,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Xiaohe => "xiaohe",
            Self::Ziranma => "ziranma",
            Self::Mspy => "mspy",
            Self::Sogou => "sogou",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "全拼",
            Self::Xiaohe => "小鹤",
            Self::Ziranma => "自然码",
            Self::Mspy => "微软",
            Self::Sogou => "搜狗",
        }
    }

    /// 配置里的方案名;无法识别的值退回全拼。
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "xiaohe" | "flypy" => Self::Xiaohe,
            "ziranma" | "zrm" => Self::Ziranma,
            "mspy" | "microsoft" => Self::Mspy,
            "sogou" => Self::Sogou,
            _ => Self::Full,
        }
    }
}

/// 无扩展载荷时使用全拼。只有测试与回放构建可按 id 直接取布局。
/// 产品宿主通过 Shuangpin::from_package 加载后调用 with_aux。
pub fn scheme(id: SchemeId, aux: bool) -> Arc<dyn Scheme> {
    #[cfg(any(test, feature = "bench-api"))]
    if let Some(layout) = Shuangpin::by_id(id.as_str()) {
        return with_aux(Arc::new(layout), aux);
    }
    #[cfg(not(any(test, feature = "bench-api")))]
    let _ = id;
    with_aux(Arc::new(FullPinyin), aux)
}

pub fn with_aux(base: Arc<dyn Scheme>, aux: bool) -> Arc<dyn Scheme> {
    if aux {
        Arc::new(AuxScheme::new(base, AuxCode::builtin()))
    } else {
        base
    }
}
