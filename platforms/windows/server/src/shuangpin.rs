//! 设置与扩展安装共用的双拼布局校验。
use crate::config::AppConfig;
use lueying_ext::manifest::{Kind, MAX_MANIFEST_BYTES, Manifest};
use std::collections::HashMap;
use std::{io::Read, path::Path};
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
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    initials: HashMap<char, String>,
    finals: HashMap<char, Vec<String>>,
    zero: HashMap<char, Vec<String>>,
}

impl Layout {
    fn valid(&self) -> bool {
        let valid_part =
            |s: &String| (1..=6).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase());
        self.initials.len() == 3
            && ['v', 'i', 'u']
                .iter()
                .all(|k| self.initials.contains_key(k))
            && self.initials.values().all(valid_part)
            && ('a'..='z').all(|k| self.finals.contains_key(&k))
            && !self.zero.is_empty()
            && self.zero.keys().all(|k| matches!(k, 'a' | 'o' | 'e'))
            && self
                .finals
                .keys()
                .all(|k| k.is_ascii_lowercase() || *k == ';')
            && self
                .finals
                .values()
                .chain(self.zero.values())
                .all(|parts| (1..=16).contains(&parts.len()) && parts.iter().all(valid_part))
    }
}

/// 仅在整包所有布局都通过校验时接受安装。
#[derive(Debug)]
pub struct Shuangpin;
impl Shuangpin {
    pub fn from_package(id: SchemeId, bytes: &[u8]) -> Option<Self> {
        if id == SchemeId::Full {
            return None;
        }
        let layouts: HashMap<String, Layout> = serde_json::from_slice(bytes).ok()?;
        if layouts.len() != SchemeId::ALL.len() - 1
            || !SchemeId::ALL[1..]
                .iter()
                .all(|scheme| layouts.get(scheme.as_str()).is_some_and(Layout::valid))
        {
            return None;
        }

        Some(Self)
    }
}
pub const ID: &str = "shuangpin";
pub const MAX_LAYOUT_BYTES: usize = 64 * 1024;

fn read(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

pub fn load(dir: &Path, id: SchemeId) -> Option<Shuangpin> {
    let manifest = Manifest::parse(&read(&dir.join("manifest.json"), MAX_MANIFEST_BYTES)?).ok()?;
    if manifest.kind != Kind::Shuangpin {
        return None;
    }
    Shuangpin::from_package(
        id,
        &read(&dir.join(manifest.payload_file()), MAX_LAYOUT_BYTES)?,
    )
}
/// 数据包不创建运行期扩展 worker。
pub fn runtime_extensions(cfg: &AppConfig) -> Vec<String> {
    cfg.extensions
        .iter()
        .filter(|id| *id != ID)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_requires_all_layouts_and_is_not_a_runtime_worker() {
        let bytes = include_bytes!("../../../../extensions/shuangpin/layouts.json");
        for id in SchemeId::ALL {
            assert_eq!(
                Shuangpin::from_package(id, bytes).is_some(),
                id != SchemeId::Full
            );
        }
        let mut broken: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        broken.as_object_mut().unwrap().remove("mspy");
        assert!(
            Shuangpin::from_package(SchemeId::Xiaohe, &serde_json::to_vec(&broken).unwrap())
                .is_none()
        );
        let cfg = AppConfig {
            extensions: vec![ID.into(), "other".into()],
            ..Default::default()
        };
        assert_eq!(runtime_extensions(&cfg), ["other"]);
    }
}
