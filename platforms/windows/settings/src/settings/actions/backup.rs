//! 配置备份的导出、导入与块解析。
//!
//! `settings::actions` 的子模块;文件对话框
//! 与时间戳助手经 `super::*` 取用。

use super::*;
use std::io::Write;

pub fn choose_backup_file(save: bool) -> Option<PathBuf> {
    let name = if save {
        format!(
            "lueying-backup-{}.txt",
            local_stamp().replace([':', ' '], "-")
        )
    } else {
        String::new()
    };
    choose_file(
        save,
        &name,
        if save {
            "导出配置备份"
        } else {
            "导入配置备份"
        },
        "备份文件 (*.txt)\0*.txt\0所有文件 (*.*)\0*.*\0\0",
        "txt",
    )
}

/// 打包磁盘上的配置与输入法服务里的词库。
pub fn backup_export(path: &std::path::Path) -> Result<(Notice, String), String> {
    let mut files: Vec<(String, String)> = Vec::new();
    for (name, path) in [
        ("config.toml", config::path()),
        ("phrases.txt", config::phrases_path()),
        ("punct.txt", config::punct_path()),
        ("apps.toml", config::apps_path()),
    ] {
        if let Some(path) = path
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            files.push((name.to_string(), text));
        }
    }
    let dictionary_error = match call(&Request::ExportUser) {
        Ok(reply) => {
            files.push(("user.tsv".to_string(), reply.user));
            None
        }
        Err(error) => Some(error),
    };
    if files.is_empty() {
        return Err(
            dictionary_error.map_or_else(|| "没有可备份的数据".into(), |error| error.to_string())
        );
    }
    let out = crate::bundle::pack(&files);
    let dir = path.parent().ok_or("没有备份目录")?;
    let written = (|| -> std::io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(out.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    })();
    written.map_err(|error| format!("导出失败：{error}"))?;
    let message = format!("已备份到 {}", path.display());
    Ok(match dictionary_error {
        Some(error) => (Notice::Info, format!("{message}。词库未备份：{error}")),
        None => (Notice::Success, message),
    })
}

pub struct RestoredBackup {
    pub config: Option<AppConfig>,
    pub dictionary: Option<Reply>,
    pub notice: Notice,
    pub message: String,
}

/// 导入配置备份，词库按管道帧大小分块合并。
pub fn backup_import(path: &std::path::Path) -> Result<RestoredBackup, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("读取失败：{error}"))?;
    if !crate::bundle::is_bundle(&text) {
        return Err("这份文件不是掠影备份".into());
    }
    let mut written = 0usize;
    let mut dictionary = None;
    let mut errors = Vec::new();
    for (name, content) in crate::bundle::unpack(&text) {
        let target = match name.as_str() {
            "user.tsv" => {
                let (reply, error) = import_user_chunks(&content);
                dictionary = reply;
                if let Some(error) = error {
                    errors.push(format!("词库恢复未完成：{error}"));
                }
                continue;
            }
            "config.toml" => config::path(),
            "phrases.txt" => config::phrases_path(),
            "punct.txt" => config::punct_path(),
            "apps.toml" => config::apps_path(),
            _ => continue,
        };
        if let Some(path) = target {
            let body = if content.is_empty() {
                content
            } else {
                format!("{content}\n")
            };
            match std::fs::write(&path, body) {
                Ok(()) => written += 1,
                Err(error) => errors.push(format!("{name} 写入失败：{error}")),
            }
        }
    }
    if written == 0 && dictionary.is_none() {
        return Err(if errors.is_empty() {
            "备份里没有可恢复的内容".into()
        } else {
            errors.join("。")
        });
    }

    let mut message = format!("已恢复 {written} 份配置文件");
    if dictionary.is_some() && errors.is_empty() {
        message.push_str("与词库");
    }
    if !errors.is_empty() {
        message.push_str(&format!("。{}", errors.join("。")));
    }
    let config = (written > 0)
        .then(config::path)
        .flatten()
        .map(|path| config::load(&path));
    let (notice, message) = reload_notice(message, if written > 0 { reload() } else { Ok(()) });
    Ok(RestoredBackup {
        config,
        dictionary,
        notice: if errors.is_empty() {
            notice
        } else {
            Notice::Info
        },
        message,
    })
}
