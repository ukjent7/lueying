//! 上屏与学习:落定候选、吃音节、词序、自动造词与误选/跳过的负反馈。
//!
//! 与 `input`、`state` 等分文件只是职责边界:`Engine` 的 inherent impl,
//! 共享 crate 根里的私有字段。跨文件调用的方法显式标为 `pub(crate)`。

use super::*;
use crate::user::{MISPICK_SECS, RecentPick, is_english_word};

impl Engine {
    /// 原样落定当前组合(回车语义):不选候选、不学习,返回拼音原文。
    /// 模块转换留给调用方,事件管线在 `process` 里统一应用。
    pub(crate) fn commit_raw(&mut self) -> Option<String> {
        let raw = self.comp.as_ref()?.raw.clone();
        self.clear_comp();
        Some(raw)
    }

    pub(crate) fn commit_enter(&mut self) -> Option<String> {
        let raw = &self.comp.as_ref()?.raw;
        if self.learning
            && !raw.contains('\'')
            && is_english_word(raw)
            && !self.modules.raw_trigger(raw)
        {
            self.user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .learn_english(raw);
        }
        self.commit_raw()
    }

    /// 逐段落定整个组合;没有候选时上屏原文。返回按序的上屏事件。
    ///
    /// 每轮都要求剩余输入严格变短:模块给出 `consume == 0` 或零长度切分时,
    /// 不能被当成「已上屏」而原地打转。
    pub(crate) fn commit_all(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(before) = self.comp.as_ref().map(|comp| comp.raw.len()) {
            let Some(text) = self.commit_highlighted(false) else {
                break;
            };
            let after = self.comp.as_ref().map_or(0, |comp| comp.raw.len());
            if after < before {
                events.push(Event::Commit(text));
            } else {
                // 零进度候选不可用:丢弃它的文字,整段原文兜底。
                if let Some(raw) = self.commit_raw() {
                    events.push(Event::Commit(raw));
                }
                break;
            }
        }
        // `commit_highlighted` 可能因坏候选返回 None 却没清组合;原文收尾,
        // 调用方拿到的组合永远为空。
        if self.comp.is_some()
            && let Some(raw) = self.commit_raw()
        {
            events.push(Event::Commit(raw));
        }
        events
    }

    /// 落定整个组合后上屏一段字面文本;已选片段不再拼进整句词条。
    pub(crate) fn commit_all_then(&mut self, text: String) -> Vec<Event> {
        let mut events = self.commit_all();
        self.phrase = None;
        events.push(Event::Commit(text));
        events
    }

    /// 上屏高亮候选;无候选时上屏原文。动作候选是命令入口:标点、切模式与
    /// 失焦落定都不执行它,退到第一条文字候选;执行只走空格/数字/点选。
    pub(crate) fn commit_highlighted(&mut self, explicit: bool) -> Option<String> {
        self.comp.as_ref()?;
        if self.cands.is_empty() {
            let raw = self.take_finished_composition().map(|c| c.raw);
            self.clear_comp();
            return raw;
        }
        let mut idx = self.hl.min(self.cands.len() - 1);
        if self.cands[idx].action.is_some() {
            idx = self
                .cands
                .iter()
                .position(|cand| cand.action.is_none())
                .unwrap_or(idx);
        }
        self.apply_consume(idx, explicit)
    }

    /// 选中动作候选:清空组合并返回完整命令 id。命令不上屏文字,组合直接结束。
    pub(crate) fn take_action(&mut self, idx: usize) -> Option<String> {
        let id = self.cands.get(idx)?.action.clone()?;
        self.clear_comp();
        Some(id)
    }

    /// 应用第 idx 个候选:上屏文本,吃掉 consume 个音节,剩余留作组合并学习。
    pub(crate) fn apply_consume(&mut self, idx: usize, explicit: bool) -> Option<String> {
        let cand = self.cands.get(idx)?.clone();
        if cand.consume == 0 {
            return None;
        }
        let cut = cand.spans.get(cand.consume - 1).map(|s| s.1)?;
        let raw = self.comp.as_ref()?.raw.clone();
        if cut == 0 || cut > raw.len() || !raw.is_char_boundary(cut) {
            return None;
        }
        // 用户明确选了字面原文而没有选动作候选:对触发词记一次同键记录;
        // 选够多次后不再注入动作候选,说明用户要的就是这段字母。
        if self.learning
            && cand.action.is_none()
            && cand.text == raw
            && let Some(action) = self.action.as_ref()
        {
            let key = raw.replace('\'', "");
            if key == action.trigger {
                let id = format!("!{}", action.id);
                self.user
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .learn_literal(&key, &id);
            }
        }
        // 学习与上下文用规范字形:繁体显示时仍写简体,切回简体不召回繁体词。
        let learn_text = cand.learning_text().to_string();
        let fixed = cand.quick || cand.no_learn || cand.verbatim_english;
        if self.learning && explicit && cand.verbatim_english {
            self.user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .learn_english(&learn_text);
        }
        // 快捷/固定候选不是词:不写用户词库,也不把日期/金额当作用词接进词序。
        // 它们也不参与同一次组合的自动造词。
        if cand.quick {
            self.quick_handled += 1;
        }
        if fixed {
            self.phrase = None;
        }
        // 用户词库的键必须和查询时的音节键一致(ni'hao),不能存原始串(nihao),
        // 否则多音节词学完也匹配不上。
        // 首页记忆保留隔音符,原样输入缓存继续使用去掉隔音符的键。
        let rest = raw[cut..].trim_start_matches('\'').to_string();
        let typed = if rest.is_empty() { &raw } else { &raw[..cut] };
        let learned = if fixed {
            String::new()
        } else {
            cand.learn_key.clone().unwrap_or_else(|| {
                self.scheme
                    .key_for_spans(&raw, &cand.spans[..cand.consume.min(cand.spans.len())])
            })
        };
        if self.learning && !fixed {
            let now = crate::user::now();
            let mut user = self.user.write().unwrap_or_else(|p| p.into_inner());
            // 只比较同语言、同一消费边界的候选。
            let comparable = |skipped: &Candidate| {
                !skipped.quick
                    && !skipped.no_learn
                    && !skipped.verbatim_english
                    && skipped
                        .consume
                        .checked_sub(1)
                        .and_then(|end| skipped.spans.get(end))
                        .is_some_and(|span| span.1 == cut)
            };
            let mispick = self.last_pick.take().filter(|pick| {
                pick.typed == typed
                    && pick.word != learn_text
                    && now.saturating_sub(pick.at) <= MISPICK_SECS
            });
            for skipped in self
                .cands
                .iter()
                .take(idx)
                .filter(|skipped| explicit && comparable(skipped))
            {
                if mispick
                    .as_ref()
                    .is_some_and(|pick| pick.word == skipped.learning_text())
                {
                    continue;
                }
                let scheme_key = self
                    .scheme
                    .key_for_spans(&raw, &skipped.spans[..skipped.consume]);
                // 纠正/补全候选的学习键是推测出来的,和原始击键的规范键不同;
                // 它们被越过不代表用户否定了正确输入。
                if skipped
                    .learn_key
                    .as_deref()
                    .is_some_and(|stored| stored != scheme_key.as_str())
                {
                    continue;
                }
                let key = skipped.learn_key.clone().unwrap_or(scheme_key);
                user.skip(&key, skipped.learning_text());
            }
            // 误选:上一次上屏的词在同一串击键下立刻被改选成别的词,那次选择不算数。
            if let Some(pick) = mispick {
                user.mispick(&pick.key, &pick.word);
            }
            if !rest.is_empty() || self.phrase.is_some() {
                user.learn_fragment(&learned, &learn_text, &self.context);
            } else {
                user.learn(&learned, &learn_text);
            }
            // 非首选位置被主动选中:这是纠正证据,权重比曝光高一级。
            // 只有吃到同一位置的普通候选才可比较。
            let corrected = explicit && self.cands.iter().take(idx).any(comparable);
            if corrected {
                user.correction(&learned, &learn_text);
            }
            if cand.groups != 0 {
                user.learn_groups(cand.groups, &self.context);
            }
            user.learn_transitions(self.last_word.as_deref(), &cand.words);
            user.learn_raw(&typed.replace('\'', ""), &learn_text, &self.context);
            if explicit {
                user.remember_pick(
                    self.scheme.manifest().id,
                    typed,
                    RecentPick {
                        word: learn_text.clone(),
                        display: cand.text.clone(),
                        key: learned.clone(),
                        spans: cand.spans[..cand.consume].to_vec(),
                        exact: cand.exact,
                        trusted: cand.trusted,
                        at: now,
                    },
                );
            }
            self.last_pick = Some(LastPick {
                typed: typed.to_string(),
                key: learned.clone(),
                word: learn_text.clone(),
                at: now,
            });
        }
        if fixed {
            // 让 `note_events` 把上一条词序切断,而不是把日期/表情记成前词。
            self.break_word_context();
        } else {
            self.last_word = cand.words.last().cloned();
            self.last_commit = if self.learning {
                crate::commit_context::CommitAnchor::new(&cand, &learn_text)
            } else {
                None
            };
            self.transition_handled += 1;
        }
        // 同一次组合里连续选词:把各段的击键、拼音与文本拼起来,整串结束时造一个
        // 整句词条。只选一次(整串或单段)时上面已经学过,不重复记。
        let phrase = if self.learning && !fixed {
            let consumed = &raw[..raw.len() - rest.len()];
            match self.phrase.take() {
                Some((mut typed_all, mut key, mut text)) => {
                    typed_all.push_str(consumed);
                    key.push('\'');
                    key.push_str(&learned);
                    text.push_str(&learn_text);
                    Some((typed_all, key, text))
                }
                None if !rest.is_empty() => {
                    Some((consumed.to_owned(), learned, learn_text.clone()))
                }
                None => None,
            }
        } else {
            None
        };
        if rest.is_empty() {
            if let Some((typed_all, key, text)) = phrase
                && text.chars().count() > 1
            {
                // 只学长 n-gram 里词典没有的那一段。整串已经是词典词时,
                // 词典词频与搭配模型已经覆盖它,再写一条用户词只会放大偏差。
                let known = self
                    .dict
                    .lookup_exact(&key)
                    .iter()
                    .any(|entry| entry.word == text);
                if !known {
                    let mut user = self.user.write().unwrap_or_else(|p| p.into_inner());
                    user.learn(&key, &text);
                    user.learn_raw(&typed_all.replace('\'', ""), &text, &self.context);
                    if explicit {
                        let at = crate::user::now();
                        let mut spans = self.scheme.segments(&typed_all);
                        if let Some(last) = spans.last_mut() {
                            last.1 = typed_all.len();
                        } else {
                            spans.push((0, typed_all.len()));
                        }
                        user.remember_pick(
                            self.scheme.manifest().id,
                            &typed_all,
                            RecentPick {
                                word: text.clone(),
                                display: text.clone(),
                                key: key.clone(),
                                spans,
                                exact: false,
                                trusted: false,
                                at,
                            },
                        );
                        self.last_pick = Some(LastPick {
                            typed: typed_all,
                            key,
                            word: text,
                            at,
                        });
                    }
                }
            }
        } else {
            self.phrase = phrase;
        }
        if rest.is_empty() {
            // 规范字形的上下文在这里写入;`note_events` 据此跳过这条提交,
            // 繁体显示也就不会把繁体字带进左邻文本。
            if !learn_text.is_ascii() {
                self.push_context(&learn_text);
                // `note_events` 据此跳过这条提交,不再把繁体显示写进上下文。
                self.context_handled += 1;
            }
            self.end_composition();
        } else {
            // 剩余拼音马上要重算:先把刚上屏的片段并入左邻上下文,下一段的
            // 候选才能看到刚形成的搭配。`note_events` 会跳过这次重复处理。
            if !learn_text.is_ascii() {
                self.push_context(&learn_text);
            }
            self.context_handled += 1;
            let comp = self.comp.as_mut()?;
            comp.raw = rest;
            // 选掉前缀后光标仍在剩余拼音末尾,继续按键才会接在后面;
            // 置 0 会让下一个字母插到最前面,变成 `htianqi`。
            comp.cursor = comp.raw.len();
            self.comp_committed = true;
            self.recompute();
        }
        Some(cand.text)
    }
}
