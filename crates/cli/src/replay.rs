//! `lueying ext replay` 的无头回放:按键序列进,候选列表出。
//!
//! Linux 上没有 TSF 与候选窗,开发扩展与查回归都靠它:读一份按键脚本,
//! 驱动与服务端同一套引擎(内置迷你词库、默认全拼、功能模块注册表),
//! 触发词按服务端同一条路径注入动作候选,输出每步的上屏、组合与候选。
//! 回放是确定性的:全新用户词库,联想关闭,不读任何系统状态。

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use lueying_core::Script;
use lueying_core::features::{Prediction, ScriptModule, registry_with_script};
use lueying_core::module::Modules;
use lueying_core::schemes::{SchemeId, scheme};
use lueying_core::{Action, Config, Engine, Event, Key, SharedUser, UserDict};
use lueying_dict::Dictionary;
use lueying_ext::manifest::Manifest;

/// `replay` 的参数。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplayArgs {
    /// 按键脚本;`None` 读标准输入。
    pub script: Option<PathBuf>,
    /// config.toml 路径;`None` 用默认位置,文件不存在就当空触发表。
    pub config: Option<PathBuf>,
    /// 命令行的触发词(`词=命令`);叠在配置之上,同名时命令行优先。
    pub triggers: Vec<(String, String)>,
}

/// 跑一遍回放,返回逐阶段的人类可读输出。
pub fn run(args: &ReplayArgs) -> Result<String, String> {
    replay_with(args, crate::extcmd::extensions_dir().as_deref())
}

/// [`run`] 的可注入版本;扩展目录由调用方给出,测试不用碰环境变量。
pub fn replay_with(args: &ReplayArgs, ext_root: Option<&Path>) -> Result<String, String> {
    let script = match &args.script {
        Some(path) => {
            fs::read_to_string(path).map_err(|e| format!("读 {}: {e}", path.display()))?
        }
        None => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("读标准输入: {e}"))?;
            text
        }
    };
    let triggers = load_triggers(args)?;
    let titles = load_titles(ext_root);
    let lookups = Lookups::new(&triggers, &titles);
    let user: SharedUser = Arc::new(RwLock::new(UserDict::new()));
    let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default())
        .with_user(user)
        .with_modules(modules())
        .with_scheme(scheme(SchemeId::Full, false));

    let mut out = String::new();
    for (index, line) in script.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let keys = parse_line(line).map_err(|e| format!("第 {} 行:{e}", index + 1))?;
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
        for key in keys {
            sync_action(&mut engine, &lookups);
            record(&mut out, &engine.process(key));
            // 最后一个键可能才凑满触发词;再同步一次让动作候选进入本行末的候选快照。
            sync_action(&mut engine, &lookups);
        }
        describe(&mut out, &engine);
    }
    Ok(out)
}

/// 功能模块注册表:与服务端同构,短语留空、联想关闭,保证输出确定。
fn modules() -> Arc<Modules> {
    registry_with_script(
        None,
        Arc::new(Prediction::with_enabled(false)),
        Arc::new(ScriptModule::new(Script::Simplified)),
    )
}

/// config.toml 的 `[triggers]` 加命令行旗标;同名词命令行覆盖配置。
fn load_triggers(args: &ReplayArgs) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if let Some(path) = args.config.clone().or_else(default_config_path)
        && path.exists()
    {
        let text = fs::read_to_string(&path).map_err(|e| format!("读 {}: {e}", path.display()))?;
        let table: toml::Table = text
            .parse()
            .map_err(|e| format!("解析 {}: {e}", path.display()))?;
        if let Some(map) = table.get("triggers").and_then(|item| item.as_table()) {
            for (trigger, command) in map {
                let Some(command) = command.as_str() else {
                    continue;
                };
                out.push((
                    trigger.trim().to_ascii_lowercase(),
                    command.trim().to_string(),
                ));
            }
        }
    }
    for (trigger, command) in &args.triggers {
        out.retain(|(existing, _)| existing != trigger);
        out.push((trigger.clone(), command.clone()));
    }
    Ok(out)
}

/// 默认 config.toml:`LUEYING_CONFIG` 优先,退回 Windows 与 XDG 常规位置。
fn default_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LUEYING_CONFIG") {
        return Some(PathBuf::from(path));
    }
    if let Some(base) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(base).join("lueying").join("config.toml"));
    }
    let base = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(base)
            .join(".config")
            .join("lueying")
            .join("config.toml"),
    )
}

/// 已安装扩展的命令标题表:完整命令 id `<扩展 id>.<命令 id>` → 标题。
/// 与服务端同一条规则:标题不在表里的命令不出动作候选。
fn load_titles(ext_root: Option<&Path>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(root) = ext_root else {
        return out;
    };
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(bytes) = fs::read(entry.path().join("manifest.json")) else {
            continue;
        };
        let Ok(manifest) = Manifest::parse(&bytes) else {
            continue;
        };
        for command in manifest.commands() {
            out.push((
                format!("{}.{}", manifest.id, command.id),
                command.title.clone(),
            ));
        }
    }
    out
}

/// 触发词 → 命令、命令 → 标题的索引:回放前建一次。
/// 旧实现每个按键把两张表各扫一遍,长脚本就是 O(键数 × 触发词数);
/// 查表还把动作候选的构造省到真正命中时才做。
struct Lookups<'a> {
    triggers: HashMap<&'a str, &'a str>,
    titles: HashMap<&'a str, &'a str>,
}

impl<'a> Lookups<'a> {
    fn new(triggers: &'a [(String, String)], titles: &'a [(String, String)]) -> Self {
        Self {
            triggers: first_wins(triggers),
            titles: first_wins(titles),
        }
    }

    /// 整串输入(去隔音符)命中的动作;命令没有在线标题就算没命中。
    fn action(&self, raw: &str) -> Option<Action> {
        // 隔音符不参与匹配;没有隔音符时借用原串,不必每键复制一份。
        let key: Cow<'_, str> = if raw.contains('\'') {
            Cow::Owned(raw.replace('\'', ""))
        } else {
            Cow::Borrowed(raw)
        };
        let command = *self.triggers.get(key.as_ref())?;
        let title = *self.titles.get(command)?;
        Some(Action {
            trigger: key.into_owned(),
            id: command.to_string(),
            title: title.to_string(),
        })
    }
}

/// 同名时保留第一条:与旧实现的 `iter().find()` 同义。
fn first_wins(pairs: &[(String, String)]) -> HashMap<&str, &str> {
    let mut map = HashMap::with_capacity(pairs.len());
    for (key, value) in pairs {
        map.entry(key.as_str()).or_insert(value.as_str());
    }
    map
}

/// 与服务端 `sync_action` 同一条路径:整串输入(去隔音符)命中触发表,
/// 且命令标题在线,才注入动作候选。
fn sync_action(engine: &mut Engine, lookups: &Lookups<'_>) {
    let action = engine
        .composition()
        .and_then(|comp| lookups.action(&comp.raw));
    engine.set_action(action);
}

/// 上屏与动作即时回显;模式切换与直通键留给组合/候选行。
fn record(out: &mut String, events: &[Event]) {
    for event in events {
        match event {
            Event::Commit(text) => {
                out.push_str("  上屏 ");
                out.push_str(text);
                out.push('\n');
            }
            Event::Action(id) => {
                out.push_str("  动作 ");
                out.push_str(id);
                out.push('\n');
            }
            _ => {}
        }
    }
}

/// 每个阶段末的状态行:组合原文与候选列表。
///
/// 候选直接借用引擎里的文本追加,不先 `join` 出一整串,也不逐条克隆。
fn describe(out: &mut String, engine: &Engine) {
    let Some(comp) = engine.composition() else {
        out.push_str("  组合 (无)\n");
        return;
    };
    let candidates = engine.candidates_detailed();
    out.push_str("  组合 ");
    out.push_str(&comp.raw);
    if candidates.is_empty() {
        out.push_str(" · 无候选\n");
        return;
    }
    out.push_str(" · 候选 ");
    for (index, candidate) in candidates.iter().enumerate() {
        if index > 0 {
            out.push_str(" / ");
        }
        out.push_str(&candidate.text);
    }
    out.push('\n');
}

/// 一行按键:字母数字逐键进;`<名字>` 是功能键;分号、引号与常用标点作标点键。
fn parse_line(line: &str) -> Result<Vec<Key>, String> {
    let mut keys = Vec::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '<' => {
                let mut name = String::new();
                let closed = loop {
                    match chars.next() {
                        Some('>') => break true,
                        Some(inner) => name.push(inner),
                        None => break false,
                    }
                };
                if !closed {
                    return Err(format!("<{name} 缺闭合的 >"));
                }
                keys.extend(special(&name)?);
            }
            // Shift+字母也原样进:真实引擎收到大写字母时先按回车语义原样
            // 落定拼音、再上屏大写,回放要能坐到同一条路径。
            'a'..='z' | 'A'..='Z' => keys.push(Key::Letter(c)),
            '0'..='9' => keys.push(Key::Digit(c as u8 - b'0')),
            ';' | '\'' | ',' | '.' | '/' | '`' => keys.push(Key::Punct(c)),
            other => {
                return Err(format!(
                    "看不懂的字符 {other:?};用字母数字、标点或 <功能键>"
                ));
            }
        }
    }
    Ok(keys)
}

/// `<功能键>` 名单;与服务端键位对齐,全小写。
fn special(name: &str) -> Result<Vec<Key>, String> {
    let key = match name.to_ascii_lowercase().as_str() {
        "space" => Key::Space,
        "enter" | "return" => Key::Enter,
        "esc" | "escape" => Key::Esc,
        "back" | "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "left" => Key::Left,
        "right" => Key::Right,
        "up" => Key::Up,
        "down" => Key::Down,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "shift" => Key::Shift,
        other => {
            return Err(format!(
                "未知功能键 <{other}>;用 space/enter/esc/back/delete/方向键/翻页/shift"
            ));
        }
    };
    Ok(vec![key])
}

#[cfg(test)]
#[path = "replay_tests.rs"]
mod tests;
