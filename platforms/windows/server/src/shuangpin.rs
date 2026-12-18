//! 设置窗扫描与服务端配置重载共用的布局入口。保留磁盘偏好，只切换实际方案。
use crate::config::{self, AppConfig};
use lueying_core::scheme::{FullPinyin, Scheme};
use lueying_core::schemes::{SchemeId, Shuangpin, with_aux};
use lueying_ext::manifest::{Kind, MAX_MANIFEST_BYTES, Manifest};
use std::{io::Read, path::Path, sync::Arc};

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

pub fn scheme(cfg: &AppConfig) -> Arc<dyn Scheme> {
    resolve(cfg, config::extensions_dir().as_deref())
}

fn resolve(cfg: &AppConfig, root: Option<&Path>) -> Arc<dyn Scheme> {
    if cfg.scheme != SchemeId::Full
        && cfg.extensions.iter().any(|id| id == ID)
        && let Some(layout) = root.and_then(|root| load(&root.join(ID), cfg.scheme))
    {
        return with_aux(Arc::new(layout), cfg.aux);
    }
    with_aux(Arc::new(FullPinyin), cfg.aux)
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
    fn installed_and_enabled_layouts_survive_config_reload_and_fall_back_safely() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(ID);
        let mut cfg = AppConfig {
            scheme: SchemeId::Xiaohe,
            extensions: vec![ID.into()],
            ..Default::default()
        };
        let current = |cfg: &AppConfig| resolve(cfg, Some(root.path()));
        assert_eq!(current(&cfg).manifest().id, "full");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            include_bytes!("../../../../extensions/shuangpin/manifest.json"),
        )
        .unwrap();
        let payload = dir.join("layouts.json");
        std::fs::write(
            &payload,
            include_bytes!("../../../../extensions/shuangpin/layouts.json"),
        )
        .unwrap();
        assert_eq!(current(&cfg).expand("code").query, "cuo'de");
        assert!(runtime_extensions(&cfg).is_empty());
        for id in SchemeId::ALL {
            cfg.scheme = id;
            assert_eq!(current(&cfg).manifest().id, id.as_str());
            cfg.extensions.clear();
            assert_eq!(current(&cfg).manifest().id, "full");
            cfg.extensions.push(ID.into());
        }
        std::fs::write(payload, b"{}").unwrap();
        assert_eq!(current(&cfg).manifest().id, "full");
    }
}
