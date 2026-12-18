//! 本地打字记录:评测语料的来源。默认关闭,只写本机,从不上传。
//!
//! 一句从句首开始,到句号、问号、感叹号、回车、失焦落定为止。组合未落定时不收句,
//! 超过长度上限的句子直接丢弃。句子分两类落盘:
//!
//! - 干净句(只有上屏,没有删除已上屏文字、没有英文直通)进 `typing-log.tsv`,
//!   列与 `dicts/eval-user-*.tsv` 相同,可直接 `lueying-bench --corpus` 使用;
//! - 编辑过的句子进 `typing-edits.tsv`,键入串是原样击键(含被删掉的字母),
//!   末列 `trail` 是完整按键流:字母与数字原样,`_` 空格,`@` 回车,`<` 组合内退格,
//!   `#` 删除已上屏文字,`^` Shift,其余键记 `~`。
//!
//! 私密输入范围与关闭学习的应用同样不记(沿用学习开关这一私密标记),
//! 这种时候未落定的句子也一并丢弃。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use crate::Engine;
use crate::types::{Event, Key};

/// 本地打字记录的显式授权。
///
/// 它与学习开关、隐私开关都是**独立**的:打字记录是评测语料的来源,
/// 默认完全关闭;打开必须是用户在设置里显式选择。
///
/// 结构上不允许“允许私密”:密码框、`Private`/`Unknown` 范围永远不授权,
/// 没有任何构造函数能把它变成真。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TypingLogGrant {
    enabled: bool,
    /// 密码/私密范围豁免。恒为 `false`;字段只为让结构体自述边界。
    private_exempt: bool,
}

impl TypingLogGrant {
    /// 未授权(默认)。
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            private_exempt: false,
        }
    }

    /// 用户在设置里显式打开。
    pub const fn explicit_opt_in() -> Self {
        Self {
            enabled: true,
            private_exempt: false,
        }
    }

    /// 当前是否收句。
    pub const fn is_enabled(self) -> bool {
        self.enabled
    }

    /// 私密/密码范围是否例外。永远为 `false`。
    pub const fn allows_private(self) -> bool {
        self.private_exempt
    }
}

/// 一次授权切换的结果。只含聚合数字,不含任何正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TypingLogTransition {
    /// 切换后的授权状态。
    pub enabled: bool,
    /// 关闭时立即丢弃的待写句子数。
    pub dropped_pending: usize,
    /// 每次关闭自增;写盘侧据此等写屏障。
    pub epoch: u64,
}

/// 句子长度上限(击键串字节数):超过就丢弃,免得没有标点的长段一直积累。
const MAX_TRAIL: usize = 200;
/// 上屏文本长度上限(字符数):超出的一律视为不可评测样本并丢弃。
const MAX_SENTENCE_CHARS: usize = 64;

/// 记录文件的保留期(天)。超过保留期的旧文件在启动时清理,避免无界积累。
pub const RETENTION_DAYS: u64 = 7;

const CLEAN_FILE: &str = "typing-log.tsv";
const EDIT_FILE: &str = "typing-edits.tsv";
const CLEAN_HEADER: &str = "# 本地打字记录(仅评测,不上传)。列: category<TAB>source<TAB>pinyin<TAB>expected<TAB>context(空)\n";
const EDIT_HEADER: &str = "# 编辑过的句子(仅评测,不上传)。pinyin 为原样击键;列: category<TAB>source<TAB>pinyin<TAB>expected<TAB>context(空)<TAB>trail\n";

/// 收齐的一句。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sentence {
    /// 干净句写 `typing-log.tsv`,编辑过的写 `typing-edits.tsv`。
    pub clean: bool,
    /// 一行 TSV,不含换行。
    pub line: String,
}

/// 单个会话的句子缓冲,只在 [`Engine`] 里用。
#[derive(Debug)]
pub(crate) struct Recorder {
    /// 显式授权。`on` 与它同义,保留旧字段名以兼容旧测试。
    grant: TypingLogGrant,
    /// 授权代次:每次关闭自增。
    epoch: u64,
    on: bool,
    /// 当前句的击键流(含编辑键)。
    trail: String,
    /// 当前句上屏的文字(删除时同步回退)。
    text: String,
    /// 没有删除已上屏文字、没有字面或英文直通。
    clean: bool,
    done: Vec<Sentence>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            grant: TypingLogGrant::disabled(),
            epoch: 0,
            on: false,
            trail: String::new(),
            text: String::new(),
            clean: true,
            done: Vec::new(),
        }
    }
}

impl Recorder {
    /// 记一次按键(`key` 为 None 表示只落定,例如失焦)与它产生的事件。
    /// `composing` 是按键前组合是否非空,`pending` 是按键后组合是否仍非空。
    fn note(&mut self, key: Option<Key>, composing: bool, pending: bool, events: &[Event]) {
        let mut end = key.is_none();
        if let Some(key) = key {
            self.trail.push(token(key, composing));
            end = key == Key::Enter;
        }
        for event in events {
            match event {
                Event::Commit(text) => {
                    // 字面文本(没有候选的拼音原文、英文)不是按拼音打出来的字。
                    if text.chars().any(|c| c.is_ascii_alphanumeric()) {
                        self.clean = false;
                    }
                    self.text.push_str(text);
                    end |= text
                        .chars()
                        .any(|c| matches!(c, '。' | '！' | '？' | '!' | '?'));
                }
                Event::Passthrough(Key::Space) => {}
                Event::Passthrough(Key::Enter) => end = true,
                Event::Passthrough(Key::Backspace | Key::SegmentBackspace) => {
                    // 删除已上屏的文字:句子被编辑过。
                    self.clean = false;
                    self.text.pop();
                }
                Event::Passthrough(_) | Event::Action(_) => self.clean = false,
                Event::Mode(_) => {}
            }
        }
        if self.trail.len() >= MAX_TRAIL {
            self.discard();
        } else if end && !pending {
            self.close();
        }
    }

    /// 句子收齐:组出一行并排队。没有拼音或文字的句子不记。
    ///
    /// 这里还有一道独立的明文闸门:即使上游误开了记录(隐私状态刚切换、
    /// 学习开关被绕过),疑似密码/密钥/证件号的句子也绝不写进明文 TSV。
    /// 该判定与长期记忆的敏感域分类共用同一份纯函数,不读配置、不落盘。
    fn close(&mut self) {
        let pinyin = letters(&self.trail);
        let expected: String = self.text.chars().filter(|c| c.is_alphanumeric()).collect();
        let too_long = expected.chars().count() > MAX_SENTENCE_CHARS;
        if !pinyin.is_empty()
            && !expected.is_empty()
            && !too_long
            && !sensitive(&expected)
            && !sensitive(&self.text)
        {
            let line = if self.clean {
                format!("user-live\tuser\t{pinyin}\t{expected}\t")
            } else {
                format!("edit-live\tuser\t{pinyin}\t{expected}\t\t{}", self.trail)
            };
            self.done.push(Sentence {
                clean: self.clean,
                line,
            });
        }
        self.discard();
    }

    /// 丢掉未落定的句子。
    fn discard(&mut self) {
        self.trail.clear();
        self.text.clear();
        self.clean = true;
    }
}

/// 明文敏感闸门:与长期记忆共用同一份分类器,避免两处口径漂移。
fn sensitive(text: &str) -> bool {
    lueying_memory::consolidate::is_sensitive(text)
}

/// 击键对应的记录字符。`composing` 区分组合内退格(删拼音)与上屏后的退格(删文字)。
fn token(key: Key, composing: bool) -> char {
    match key {
        Key::Letter(c) => c,
        Key::Digit(d) => char::from(b'0' + d.min(9)),
        Key::Space => '_',
        Key::Enter => '@',
        Key::Backspace | Key::SegmentBackspace if composing => '<',
        Key::Backspace | Key::SegmentBackspace => '#',
        Key::Shift => '^',
        Key::Punct(p) if !"<#@_^~".contains(p) => p,
        _ => '~',
    }
}

/// 击键流里留下的小写字母:组合内退格删掉前一个字母。
fn letters(trail: &str) -> String {
    let mut out = String::new();
    for c in trail.chars() {
        match c {
            '<' => {
                out.pop();
            }
            'a'..='z' => out.push(c),
            _ => {}
        }
    }
    out
}

impl Engine {
    /// 打开或关闭本地打字记录(旧接口,设置里的开关)。
    ///
    /// 等价于显式授权/撤销授权;关闭时丢掉未落定的句子并推进授权代次,
    /// 让写盘侧知道必须等写屏障。
    pub fn set_typing_log(&mut self, on: bool) {
        let _ = self.authorize_typing_log(if on {
            TypingLogGrant::explicit_opt_in()
        } else {
            TypingLogGrant::disabled()
        });
    }

    /// 按显式授权开关本地打字记录。
    ///
    /// 关闭是**立即生效**的:停收、丢弃全部待写句子与当前未落定的句流。
    /// 写盘侧必须在这之后等写屏障,保证不再出现一个明文字节。
    pub fn authorize_typing_log(&mut self, grant: TypingLogGrant) -> TypingLogTransition {
        let enabled = grant.is_enabled();
        let mut dropped = 0usize;
        if !enabled {
            dropped = self.typing.done.len();
            self.typing.epoch = self.typing.epoch.saturating_add(1);
        }
        self.typing.grant = grant;
        self.typing.on = enabled;
        if !enabled {
            // 撤销即丢弃待写队列:已收齐但还没交给落盘线程的句子立即作废。
            self.typing.done.clear();
            self.typing.discard();
        }
        TypingLogTransition {
            enabled,
            dropped_pending: dropped,
            epoch: self.typing.epoch,
        }
    }

    /// 当前显式授权。
    pub fn typing_log_grant(&self) -> TypingLogGrant {
        self.typing.grant
    }

    /// 授权代次;每次撤销自增。写盘侧据此等写屏障。
    pub fn typing_log_epoch(&self) -> u64 {
        self.typing.epoch
    }

    /// 取走已收齐的句子,由调用方落盘。
    pub fn take_typing_log(&mut self) -> Vec<Sentence> {
        std::mem::take(&mut self.typing.done)
    }

    /// 把一次按键或落定交给记录器;私密输入范围里整句丢弃。
    pub(crate) fn note_typing(&mut self, key: Option<Key>, composing: bool, events: &[Event]) {
        if !self.typing.on {
            return;
        }
        // 三重独立闸门:显式授权、学习开关、隐私/密码范围。任一关闭都
        // 立即停收并丢弃未落定的句子;密码/私密标志永不进入记录器。
        if !self.typing.grant.is_enabled()
            || !self.learning
            || self.privacy.is_restricted()
            || !self.access.can_capture
        {
            self.typing.discard();
            return;
        }
        let pending = self.comp.is_some();
        self.typing.note(key, composing, pending, events);
    }
}

/// 把句子追加到记录目录:干净句进 `typing-log.tsv`,编辑过的进 `typing-edits.tsv`。
/// 没有对应的句子就不建文件,也不建目录。
pub fn append(dir: &Path, sentences: &[Sentence]) -> std::io::Result<()> {
    for (clean, name, header) in [
        (true, CLEAN_FILE, CLEAN_HEADER),
        (false, EDIT_FILE, EDIT_HEADER),
    ] {
        let lines: Vec<&str> = sentences
            .iter()
            .filter(|sentence| sentence.clean == clean)
            .map(|sentence| sentence.line.as_str())
            .collect();
        if lines.is_empty() {
            continue;
        }
        std::fs::create_dir_all(dir)?;
        let path = dir.join(name);
        let mut text = String::new();
        if !path.exists() {
            text.push_str(header);
        }
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(text.as_bytes())?;
    }
    Ok(())
}

/// 按保留期清理旧记录文件:只动本模块自己的两份文件,缺失不算错。
///
/// 返回删除的文件数。启动时调用一次即可;不做后台定时器,避免额外的
/// 明文读写与线程。
pub fn prune(dir: &Path, keep_days: u64) -> std::io::Result<usize> {
    let max_age = std::time::Duration::from_secs(keep_days.max(1) * 86_400);
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for name in [CLEAN_FILE, EDIT_FILE] {
        let path = dir.join(name);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let too_old = now
            .duration_since(modified)
            .map(|age| age > max_age)
            .unwrap_or(false);
        if too_old {
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(removed)
}

/// 清空记录:删掉两份记录文件,缺失的不算错。
pub fn clear(dir: &Path) -> std::io::Result<()> {
    for name in [CLEAN_FILE, EDIT_FILE] {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "typing_log_tests.rs"]
mod tests;

#[cfg(test)]
mod pkg10_tests {
    use super::*;

    #[test]
    fn sensitive_commits_never_reach_the_plaintext_recorder() {
        let mut recorder = Recorder::default();
        // 默认关闭:不打开记录器时不会产生任何句子。
        assert!(!recorder.on);
        recorder.on = true;
        recorder.note(
            Some(Key::Letter('m')),
            false,
            false,
            &[Event::Commit("密码是123456".into())],
        );
        // 失焦/回车落定这一句:敏感闸门在 close 里生效。
        recorder.note(None, false, false, &[]);
        assert!(
            recorder.done.is_empty(),
            "疑似密码/密钥的句子绝不能写进明文记录"
        );
        recorder.note(
            Some(Key::Letter('w')),
            false,
            false,
            &[Event::Commit("微笑".into())],
        );
        recorder.note(None, false, false, &[]);
        assert_eq!(recorder.done.len(), 1, "普通句子照常记录");
        assert!(recorder.done[0].clean);
    }
}

#[cfg(test)]
mod pkg17_grant_tests {
    use std::sync::Arc;

    use super::*;
    use crate::{Config, Engine, PrivacyState};

    fn engine() -> Engine {
        let (dict, bad) = lueying_dict::Dictionary::from_text("你\t1000\tni\n");
        assert_eq!(bad, 0);
        Engine::new(Arc::new(dict), Config::default())
    }

    fn sentence() -> Sentence {
        Sentence {
            clean: true,
            line: "user-live\tuser\tni\t你\t".into(),
        }
    }

    #[test]
    fn the_grant_is_separate_explicit_and_never_allows_private() {
        let mut engine = engine();
        assert!(!engine.typing_log_grant().is_enabled(), "默认必须完全关闭");
        assert!(!engine.typing_log_grant().allows_private());
        assert!(!TypingLogGrant::explicit_opt_in().allows_private());
        assert!(!TypingLogGrant::disabled().allows_private());

        let first = engine.authorize_typing_log(TypingLogGrant::explicit_opt_in());
        assert!(first.enabled);
        assert_eq!(first.epoch, 0, "打开不推进撤销代");
        assert_eq!(engine.typing_log_epoch(), 0);

        // 队列里有未落盘的句子:撤销必须立即丢弃并推进代次。
        engine.typing.done.push(sentence());
        let revoked = engine.authorize_typing_log(TypingLogGrant::disabled());
        assert!(!revoked.enabled);
        assert_eq!(revoked.dropped_pending, 1, "撤销即丢弃待写队列");
        assert_eq!(revoked.epoch, 1);
        assert_eq!(engine.typing_log_epoch(), 1);
        assert!(engine.take_typing_log().is_empty());
    }

    #[test]
    fn revoking_drops_partial_and_completed_sentences_and_advances_the_epoch() {
        let mut engine = engine();
        engine.learning = true;
        engine.privacy = PrivacyState::Normal;
        engine.access.can_capture = true;
        engine.authorize_typing_log(TypingLogGrant::explicit_opt_in());

        // 已完成句:按 n 组合上屏「你」,再失焦落定。
        engine.note_typing(Some(Key::Letter('n')), false, &[Event::Commit("你".into())]);
        engine.note_typing(None, false, &[]);
        assert_eq!(engine.typing.done.len(), 1, "先积累一句已完成句");

        // 部分句:只打键、不落定。
        engine.note_typing(Some(Key::Letter('n')), false, &[Event::Commit("你".into())]);
        engine.note_typing(Some(Key::Letter('i')), true, &[]);
        assert!(!engine.typing.trail.is_empty(), "先积累一句部分句");

        let revoked = engine.authorize_typing_log(TypingLogGrant::disabled());
        assert_eq!(revoked.dropped_pending, 1, "已完成句立即作废");
        assert_eq!(revoked.epoch, 1, "撤权必须推进授权代");
        assert!(!revoked.enabled);
        assert!(engine.take_typing_log().is_empty());
        assert!(engine.typing.done.is_empty());
        assert!(
            engine.typing.trail.is_empty() && engine.typing.text.is_empty(),
            "部分句也必须同时清空"
        );

        // 立即重开:旧代的部分句不会复活,新句照常收。
        let reopened = engine.authorize_typing_log(TypingLogGrant::explicit_opt_in());
        assert!(reopened.enabled);
        assert_eq!(reopened.epoch, 1, "打开不推进代次");
        assert!(engine.take_typing_log().is_empty());
        engine.note_typing(Some(Key::Letter('n')), false, &[Event::Commit("你".into())]);
        engine.note_typing(None, false, &[]);
        assert_eq!(engine.take_typing_log().len(), 1);
    }

    #[test]
    fn learning_privacy_and_grant_are_three_independent_gates() {
        let mut engine = engine();
        engine.learning = true;
        engine.privacy = PrivacyState::Normal;
        engine.access.can_capture = true;
        engine.authorize_typing_log(TypingLogGrant::explicit_opt_in());
        engine.note_typing(Some(Key::Letter('n')), false, &[Event::Commit("你".into())]);
        assert_eq!(engine.typing.text, "你", "授权打开且普通范围才收");
        assert_eq!(engine.typing.trail, "n");

        // 学习关闭:立即停收并丢弃未落定的句子。
        engine
            .typing
            .note(Some(Key::Letter('n')), false, false, &[]);
        engine.learning = false;
        engine.note_typing(Some(Key::Letter('i')), true, &[]);
        assert!(engine.typing.text.is_empty() && engine.typing.trail.is_empty());

        // 学习恢复,但隐私受限:同样零收集。
        engine.learning = true;
        engine.privacy = PrivacyState::Private;
        engine.access.can_capture = false;
        engine.note_typing(None, false, &[Event::Commit("你".into())]);
        assert!(engine.typing.text.is_empty(), "私密范围永不进入记录器");
        assert!(!engine.typing.grant.allows_private());

        // 密码样式句子:即使授权、普通范围,也被明文闸门挡掉。
        engine.privacy = PrivacyState::Normal;
        engine.access.can_capture = true;
        engine.note_typing(None, false, &[Event::Commit("密码是123456".into())]);
        engine.note_typing(None, false, &[]);
        assert!(engine.take_typing_log().is_empty(), "密码永不进明文记录");
    }
}
