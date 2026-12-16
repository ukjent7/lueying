//! 组合编辑:写入字符、回删、按音节移动与删除、清空组合。
//!
//! 与 `input`、`state` 等分文件只是职责边界:`Engine` 的 inherent impl,
//! 共享 crate 根里的私有字段。跨文件调用的方法显式标为 `pub(crate)`。

use super::*;

impl Engine {
    /// 把快捷/表达式字符写进组合;组合已满时返回 `false`,由调用方落定。
    pub(crate) fn compose_char(&mut self, c: char) -> bool {
        let inserted = {
            let Some(comp) = self.comp.as_mut() else {
                return false;
            };
            if comp.raw.len() >= MAX_RAW {
                false
            } else {
                comp.raw.insert(comp.cursor, c);
                // 光标是字节偏移;方案符号可能是多字节标点,不能只加 1。
                comp.cursor += c.len_utf8();
                true
            }
        };
        if inserted {
            self.recompute();
        }
        inserted
    }

    pub(crate) fn try_insert_apostrophe(&mut self) {
        let full_pinyin = self.scheme.manifest().id == "full";
        let ok = if let Some(comp) = self.comp.as_ref() {
            comp.seg_spans.iter().rev().any(|&(s, e)| {
                if e != comp.cursor {
                    return false;
                }
                let segment = &comp.raw[s..e];
                lueying_dict::syllables::is_syllable(segment)
                    || (full_pinyin && crate::channel::is_initial(segment))
            })
        } else {
            false
        };
        if ok
            && let Some(comp) = self.comp.as_mut()
            && comp.raw.len() < MAX_RAW
        {
            comp.raw.insert(comp.cursor, '\'');
            comp.cursor += 1;
            self.recompute();
        }
    }

    /// 逐字母回删/前删;与微软拼音、微信输入法一致,不按音节整段删。
    pub(crate) fn delete_char(&mut self, left: bool) {
        let Some(comp) = self.comp.as_mut() else {
            return;
        };
        if left {
            let Some((at, _)) = comp.raw[..comp.cursor].char_indices().next_back() else {
                return;
            };
            comp.raw.remove(at);
            comp.cursor = at;
        } else {
            let Some(c) = comp.raw[comp.cursor..].chars().next() else {
                return;
            };
            let end = comp.cursor + c.len_utf8();
            comp.raw.replace_range(comp.cursor..end, "");
        }
        if comp.raw.is_empty() {
            self.end_composition();
        } else {
            self.recompute();
        }
    }

    /// 光标左右移动一个字符。
    pub(crate) fn move_cursor_char(&mut self, dir: i32) {
        let Some(comp) = self.comp.as_mut() else {
            return;
        };
        comp.cursor = if dir < 0 {
            comp.raw[..comp.cursor]
                .char_indices()
                .next_back()
                .map_or(0, |(at, _)| at)
        } else {
            comp.raw[comp.cursor..]
                .chars()
                .next()
                .map_or(comp.raw.len(), |c| comp.cursor + c.len_utf8())
        };
    }

    /// Ctrl+Left/Ctrl+Right:按音节移动光标。音节边界取音节图的最长匹配路径,
    /// 与候选无关;隔音符只当分隔,不占音节。
    pub(crate) fn move_segment(&mut self, dir: i32) {
        let Some(comp) = self.comp.as_ref() else {
            return;
        };
        let spans = self.scheme.segments(&comp.raw);
        let bytes = comp.raw.as_bytes();
        let cursor = comp.cursor;
        let next = if dir < 0 {
            let mut at = cursor;
            while at > 0 && bytes[at - 1] == b'\'' {
                at -= 1;
            }
            spans
                .iter()
                .rev()
                .find(|span| span.0 < at && at <= span.1)
                .map_or(0, |span| span.0)
        } else {
            let mut at = cursor;
            while at < bytes.len() && bytes[at] == b'\'' {
                at += 1;
            }
            spans
                .iter()
                .find(|span| span.0 <= at && at < span.1)
                .map_or(bytes.len(), |span| span.1)
        };
        if let Some(comp) = self.comp.as_mut() {
            comp.cursor = next;
        }
    }

    /// Ctrl+Backspace/Ctrl+Delete:删除光标前/后一个音节,连同相邻的一个隔音符。
    pub(crate) fn delete_segment(&mut self, left: bool) {
        let Some(comp) = self.comp.as_ref() else {
            return;
        };
        let mut raw = comp.raw.clone();
        let cursor = comp.cursor;
        let spans = self.scheme.segments(&raw);
        let bytes = raw.as_bytes();
        let (mut start, mut end) = if left {
            let mut at = cursor;
            while at > 0 && bytes[at - 1] == b'\'' {
                at -= 1;
            }
            let Some(span) = spans.iter().rev().find(|span| span.0 < at && at <= span.1) else {
                return;
            };
            (span.0, cursor)
        } else {
            let mut at = cursor;
            while at < bytes.len() && bytes[at] == b'\'' {
                at += 1;
            }
            let Some(span) = spans.iter().find(|span| span.0 <= at && at < span.1) else {
                return;
            };
            (cursor, span.1)
        };
        // 删掉音节时连同它一侧的隔音符一起收走,避免留下孤立的 `'`。
        if start > 0 && bytes[start - 1] == b'\'' {
            start -= 1;
        } else if end < bytes.len() && bytes[end] == b'\'' {
            end += 1;
        }
        if start >= end {
            return;
        }
        raw.replace_range(start..end, "");
        if raw.is_empty() {
            self.clear_comp();
            return;
        }
        if let Some(comp) = self.comp.as_mut() {
            comp.raw = raw;
            comp.cursor = start.min(comp.raw.len());
        }
        self.recompute();
    }

    pub(crate) fn take_finished_composition(&mut self) -> Option<Composition> {
        let comp = self.comp.take()?;
        // 宿主可能恢复先前的左邻文本,但已推进的学习修订不会倒退。
        // 先放开共享读锁,再析构失效的束和词命中。
        let revision = self
            .user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .revision();
        self.charts.discard_old_revision(revision);
        Some(comp)
    }

    /// 组合结束后的统一收尾:丢掉图表、分段造词状态与候选,并推进版本号。
    pub(crate) fn end_composition(&mut self) {
        drop(self.take_finished_composition());
        self.comp_committed = false;
        self.phrase = None;
        self.cands.clear();
        self.hidden.clear();
        self.hidden_reasons.clear();
        // 组合结束:输入证据视图也随之失效,不能留下上一串的 raw/音节图。
        self.frame = None;
        self.hl = 0;
        self.page = 0;
        self.bump_revision();
    }

    pub(crate) fn clear_comp(&mut self) {
        self.end_composition();
    }

    /// 空闲态退格:组合内退格只编辑拼音(`delete_char`),绝不触发上屏撤回;
    /// 上屏后的退格按连续链判定是完整删除、部分删除还是无法判断。
    pub(crate) fn note_idle_backspace(&mut self) {
        self.handle_host_deletion(1);
    }

    /// 空闲态前删/整词删除:删除范围无法精确映射到本 IME 片段。
    /// 断链只禁止跨片段学习与负反馈,按键仍照常直通。
    pub(crate) fn note_idle_forward_delete(&mut self) {
        self.break_continuity(lueying_memory::provenance::ChainBreak::UnknownSelection);
    }
}
