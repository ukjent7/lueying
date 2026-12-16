//! 上屏与学习:落定候选、吃音节、词序、自动造词与误选/跳过的负反馈。
//!
//! 所有学习动作先收进 [`LearningDelta`],再交给提交事务决定何时生效:
//! `Immediate` 模式下登记后立刻确认并应用,与旧行为逐条等价;
//! `DeferredAck` 模式下只登记 [`CommitIntent`],宿主确认前共享词库零变化。
//!
//! 与 `input`、`state` 等分文件只是职责边界:`Engine` 的 inherent impl,
//! 共享 crate 根里的私有字段。跨文件调用的方法显式标为 `pub(crate)`。

use lueying_memory::event::IntentProof;
use lueying_ranking::{CandidateId, LearnPolicy};

use super::*;
use crate::commit_intent::{CommitSelection, LearningAction, LearningDelta, RecentPickRecord};
use crate::user::{MISPICK_SECS, fragment_context, group_scope, is_english_word};

impl Engine {
    /// 原样落定当前组合(回车语义):不选候选、不学习,返回拼音原文。
    /// 模块转换留给调用方,事件管线在 `process` 里统一应用。
    pub(crate) fn commit_raw(&mut self) -> Option<String> {
        let raw = self.comp.as_ref()?.raw.clone();
        self.clear_comp();
        Some(raw)
    }

    pub(crate) fn commit_enter(&mut self) -> Option<String> {
        let raw = self.comp.as_ref()?.raw.clone();
        let english = self.learning
            && !raw.contains('\'')
            && is_english_word(&raw)
            && !self.modules.raw_trigger(&raw);
        let mut delta = LearningDelta::new();
        if english {
            delta.push(LearningAction::LearnEnglish { word: raw.clone() });
        }
        let intent = self.make_commit_intent(
            CandidateId::UNASSIGNED,
            raw.clone(),
            (0, 0),
            raw.clone(),
            raw.clone(),
            if english {
                LearnPolicy::EnglishExplicit
            } else {
                LearnPolicy::None
            },
            IntentProof::EnterConfirm,
            // 原样落定不是「在这个键下选了这个词」,不产生短期记忆绑定。
            None,
            delta,
        );
        self.dispatch_commit_intent(intent);
        self.commit_handled = self.commit_handled.saturating_add(1);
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
                // 零进度候选不可用:刚登记的意图不会上屏,撤销它的计数。
                self.commit_handled = self.commit_handled.saturating_sub(1);
                // 整段原文兜底;它没有提交意图,会切断连续链。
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

        // 学习动作只收集、不执行;是否落地由提交事务决定。
        let mut delta = LearningDelta::new();
        // 用户明确选了字面原文而没有选动作候选:对触发词记一次同键记录;
        // 选够多次后不再注入动作候选,说明用户要的就是这段字母。
        if self.learning
            && cand.action.is_none()
            && cand.text == raw
            && let Some(action) = self.action.as_ref()
        {
            let key = raw.replace('\'', "");
            if key == action.trigger {
                delta.push(LearningAction::LearnLiteral {
                    key,
                    action: format!("!{}", action.id),
                });
            }
        }
        // 学习与上下文用规范字形:繁体显示时仍写简体,切回简体不召回繁体词。
        let learn_text = cand.learning_text().to_string();
        let mixed = matches!(
            crate::candidate_pool::learn_policy_of(&cand),
            LearnPolicy::MixedExplicit
        );
        let fixed = cand.quick || cand.no_learn || cand.verbatim_english;
        // 混合候选只允许“英文词本身”的明确确认,绝不落回普通中文自动学习;
        // 完整混合表达由 `LearnPolicy::MixedExplicit` 留在提交事务里。
        let no_auto_learn = fixed || mixed;
        if self.learning && explicit && cand.verbatim_english {
            delta.push(LearningAction::LearnEnglish {
                word: learn_text.clone(),
            });
        }
        if self.learning && explicit && mixed {
            for word in cand
                .words
                .iter()
                .filter(|word| word.len() >= 2 && word.bytes().all(|b| b.is_ascii_alphabetic()))
            {
                delta.push(LearningAction::LearnEnglish { word: word.clone() });
            }
        }
        // 快捷/固定候选不是词:不写用户词库,也不把日期/金额当作用词接进词序。
        // 它们也不参与同一次组合的自动造词。
        if cand.quick {
            self.quick_handled += 1;
        }
        if no_auto_learn {
            self.phrase = None;
        }
        // 用户词库的键必须和查询时的音节键一致(ni'hao),不能存原始串(nihao),
        // 否则多音节词学完也匹配不上。
        // 首页记忆保留隔音符,原样输入缓存继续使用去掉隔音符的键。
        let rest = raw[cut..].trim_start_matches('\'').to_string();
        let typed = if rest.is_empty() { &raw } else { &raw[..cut] };
        let learned = if no_auto_learn {
            String::new()
        } else {
            cand.learn_key.clone().unwrap_or_else(|| {
                self.scheme
                    .key_for_spans(&raw, &cand.spans[..cand.consume.min(cand.spans.len())])
            })
        };
        let mut last_pick = None;
        if self.learning && !no_auto_learn {
            let now = crate::user::now();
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
                delta.push(LearningAction::Skip {
                    key,
                    word: skipped.learning_text().to_string(),
                });
            }
            // 误选:上一次上屏的词在同一串击键下立刻被改选成别的词,那次选择不算数。
            if let Some(pick) = &mispick {
                delta.push(LearningAction::Mispick {
                    key: pick.key.clone(),
                    word: pick.word.clone(),
                });
            }
            if !rest.is_empty() || self.phrase.is_some() {
                delta.push(LearningAction::LearnFragment {
                    key: learned.clone(),
                    word: learn_text.clone(),
                    scope: fragment_context(&self.context),
                });
            } else {
                delta.push(LearningAction::Learn {
                    key: learned.clone(),
                    word: learn_text.clone(),
                });
            }
            // 非首选位置被主动选中:这是纠正证据,权重比曝光高一级。
            // 只有吃到同一位置的普通候选才可比较。
            let corrected = explicit && self.cands.iter().take(idx).any(comparable);
            if corrected {
                delta.push(LearningAction::Correction {
                    key: learned.clone(),
                    word: learn_text.clone(),
                });
            }
            if cand.groups != 0 {
                delta.push(LearningAction::LearnGroups {
                    mask: cand.groups,
                    scope: group_scope(&self.context),
                });
            }
            delta.push(LearningAction::LearnTransitions {
                previous: self.last_word.clone(),
                words: cand.words.clone(),
            });
            delta.push(LearningAction::LearnRaw {
                typed: typed.replace('\'', ""),
                word: learn_text.clone(),
                scope: fragment_context(&self.context),
            });
            if explicit {
                delta.push(LearningAction::RememberPick {
                    scheme: self.scheme.manifest().id,
                    pick: RecentPickRecord {
                        typed: typed.to_string(),
                        word: learn_text.clone(),
                        display: cand.text.clone(),
                        key: learned.clone(),
                        spans: cand.spans[..cand.consume].to_vec(),
                        exact: cand.exact,
                        trusted: cand.trusted,
                        at: now,
                    },
                });
            }
            last_pick = Some(LastPick {
                typed: typed.to_string(),
                key: learned.clone(),
                word: learn_text.clone(),
                at: now,
                commit_id: None,
            });
        }
        if no_auto_learn {
            // 混合候选与快捷/固定候选一样切断中文词序:不把英文词当成中文前词。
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
        let building_phrase = self.phrase.is_some();
        let phrase = if self.learning && !no_auto_learn {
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
                    Some((consumed.to_owned(), learned.clone(), learn_text.clone()))
                }
                None => None,
            }
        } else {
            None
        };
        let mut phrase_pick = None;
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
                    delta.push_sentence(LearningAction::Learn {
                        key: key.clone(),
                        word: text.clone(),
                    });
                    delta.push_sentence(LearningAction::LearnRaw {
                        typed: typed_all.replace('\'', ""),
                        word: text.clone(),
                        scope: fragment_context(&self.context),
                    });
                    if explicit {
                        let at = crate::user::now();
                        let mut spans = self.scheme.segments(&typed_all);
                        if let Some(last) = spans.last_mut() {
                            last.1 = typed_all.len();
                        } else {
                            spans.push((0, typed_all.len()));
                        }
                        delta.push_sentence(LearningAction::RememberPick {
                            scheme: self.scheme.manifest().id,
                            pick: RecentPickRecord {
                                typed: typed_all.clone(),
                                word: text.clone(),
                                display: text.clone(),
                                key: key.clone(),
                                spans,
                                exact: false,
                                trusted: false,
                                at,
                            },
                        });
                        phrase_pick = Some(LastPick {
                            typed: typed_all,
                            key,
                            word: text,
                            at,
                            commit_id: None,
                        });
                    }
                }
            }
        } else {
            self.phrase = phrase;
        }
        let pick_from_this_commit = last_pick.is_some() || phrase_pick.is_some();
        if let Some(pick) = last_pick.or(phrase_pick) {
            self.last_pick = Some(pick);
        }

        // 到这里学习动作已全部确定:立即模式当场执行,延迟模式只登记意图。
        let intent_proof = if explicit && cand.verbatim_english {
            IntentProof::EnglishConfirm
        } else if explicit {
            IntentProof::ExplicitSelection
        } else if building_phrase {
            IntentProof::PhraseBuild
        } else {
            IntentProof::AutoCommit
        };
        // 短期记忆只绑「真正的候选选择」:快捷项、固定项与动作不是词。
        // 判定与旧 `Confirmation::capture` 一致:no_learn / quick / 动作 不绑。
        let selection =
            (!cand.no_learn && !cand.quick && cand.action.is_none()).then(|| CommitSelection {
                index: idx,
                explicit,
                typed: typed.to_string(),
            });
        let intent = self.make_commit_intent(
            CandidateId(idx as u32),
            raw.clone(),
            (0, cut),
            learn_text.clone(),
            cand.text.clone(),
            crate::candidate_pool::learn_policy_of(&cand),
            intent_proof,
            selection,
            delta,
        );
        if pick_from_this_commit && let Some(pick) = self.last_pick.as_mut() {
            pick.commit_id = Some(intent.commit_id);
        }
        self.commit_handled = self.commit_handled.saturating_add(1);
        self.dispatch_commit_intent(intent);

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
