//! 用户词库:个人学习的唯一存储,全局一份,不分应用。
//!
//! 学的东西有三类:读音词(学习键 + 词)、原样输入(用户实际敲的字母 + 词)与词序(前词 → 后词)。
//! 三者共用一个记忆模型 [`Memory`]:每用一次,记忆稳定度随之增长;不用时按幂律遗忘;条目永不删除。
//! 误选与跳过只减弱记忆,没有任何手动删除入口。
//!
//! 打字习惯(模糊组、快捷词抑制)不是词的记忆,单独放在 `user_typing`。
//!
//! 文件布局:`user_learn` 放学习与打分,`user_io` 放导出与导入。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(all(not(test), feature = "sim-clock"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::user_typing::Typing;

const DAY_SECS: u64 = 86_400;

/// 遗忘曲线取 FSRS-4.5/5 公布的幂律形式 R(t, S) = (1 + F·t/S)^C,C = −0.5。
/// F 由「t = S 时保持率为 0.9」反解:F = 0.9^(1/C) − 1 = 0.9^(−2) − 1 = 19/81。
/// 稳定度 S 的单位是天,即保持率降到 0.9 所需的天数。
const FORGET_C: f64 = -0.5;
const FORGET_F: f64 = 19.0 / 81.0;
/// 第一次使用后的稳定度:一天后保持率约 0.9。之后每次在保持率 R 下使用,
/// 稳定度乘 (2 − R):刚用过就再用几乎不增长,久不用才再用时增长接近一倍。
const INITIAL_STABILITY: f64 = 1.0;

/// 层级达到这个值才抢首位:期望仍记得的使用次数达到两次,即「新词两三次才成为首选」。
/// 阈值唯一定义在 `lueying-ranking`,发布器的首位资格约束复用同一常量。
pub(crate) const PROMOTE_LEVEL: f64 = lueying_ranking::PROMOTE_LEVEL;
/// 误选惩罚的遗忘门槛:误选记号按初始稳定度衰减,保持率跌破一半即解除。
const MISS_FLOOR: f64 = 0.5;
/// 「立刻删掉重打」的时间窗口(秒):上屏后这段时间内同键改选别的词,算误选。
pub(crate) const MISPICK_SECS: u64 = 60;
/// 主动选词可保留首页位置的会话窗口(秒)。
pub(crate) const RECENT_PICK_SECS: u64 = 1800;

/// 模拟时钟(秒);0 表示用系统时钟。只在测试与 `sim-clock` 特性下存在,产品构建没有这个口子。
#[cfg(all(not(test), feature = "sim-clock"))]
static SIM_NOW: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    // Unit tests run in parallel and use different simulated times.
    static SIM_NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 固定学习用的当前时间(秒);传 0 恢复系统时钟。仅供评测与测试使用(需 `sim-clock` 特性)。
#[cfg(any(test, feature = "sim-clock"))]
pub fn set_sim_now(secs: u64) {
    #[cfg(test)]
    SIM_NOW.set(secs);
    #[cfg(not(test))]
    SIM_NOW.store(secs, Ordering::Relaxed);
}

pub(crate) fn now() -> u64 {
    #[cfg(any(test, feature = "sim-clock"))]
    {
        #[cfg(test)]
        let sim = SIM_NOW.get();
        #[cfg(not(test))]
        let sim = SIM_NOW.load(Ordering::Relaxed);
        if sim != 0 {
            return sim;
        }
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 当前天数。解码的前缀图按天失效:记忆随时间衰减,同一天内的变化忽略不计。
pub(crate) fn day() -> u64 {
    now() / DAY_SECS
}

/// 从 `last` 到 `now` 的天数。
fn elapsed_days(last: u64, now: u64) -> f64 {
    now.saturating_sub(last) as f64 / DAY_SECS as f64
}

/// 稳定度为 `stability` 天时,过了 `days` 天的保持率。
pub(crate) fn retention(stability: f64, days: f64) -> f64 {
    (1.0 + FORGET_F * days / stability).powf(FORGET_C)
}

/// 一条记忆:使用次数、稳定度与最近一次使用时刻。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Memory {
    pub uses: u32,
    pub stability: f64,
    pub last: u64,
}

impl Memory {
    /// 按当前时刻的有效层级:期望仍记得的使用次数,再减去首次使用(首次不算证据)。
    /// 刚用过三次时为 2;闲置后保持率下降,层级随之下降,直到归零。
    pub(crate) fn level(&self, now: u64) -> f64 {
        if self.uses == 0 {
            return 0.0;
        }
        let kept = retention(self.stability, elapsed_days(self.last, now));
        (f64::from(self.uses) * kept - 1.0).max(0.0)
    }

    /// 原样输入缓存的层级:同一击键串用过一次就有证据。
    /// 词键记忆要扣掉首次「曝光」,这里不扣——用户确实把整串打出来并选了这个词。
    pub(crate) fn cache_level(&self, now: u64) -> f64 {
        if self.uses == 0 {
            return 0.0;
        }
        let kept = retention(self.stability, elapsed_days(self.last, now));
        let level = f64::from(self.uses) * kept;
        if self.uses == 1 {
            level.min(PROMOTE_LEVEL.next_down())
        } else {
            level
        }
    }

    /// 一次使用:先按当前保持率增长稳定度,再记下这次时刻。
    pub(crate) fn reinforce(&mut self, now: u64) {
        if self.uses == 0 {
            self.stability = INITIAL_STABILITY;
        } else {
            let kept = retention(self.stability, elapsed_days(self.last, now));
            self.stability *= 2.0 - kept;
        }
        self.uses = self.uses.saturating_add(1);
        self.last = now;
    }

    /// 负反馈:撤销一次使用(跳过或误选),稳定度与时刻保持不变。
    pub(crate) fn weaken(&mut self) {
        self.uses = self.uses.saturating_sub(1);
    }

    /// 撤销一次负反馈:撤回一个 Skip/Mispick 提交时把当时减掉的这次使用还回来。
    /// 稳定度与时刻同样不变,与 [`Self::weaken`] 对称。
    pub(crate) fn restore(&mut self) {
        self.uses = self.uses.saturating_add(1);
    }
}

/// 纠正证据:用户在非首选位置主动选过一次这个词。
///
/// 与 `Memory.uses` 分开记:曝光只说明「用户用了这个词」,纠正才说明
/// 「模型原来的首选不对」。权重按半衰期衰减,一次误选会把它撤回。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Corrected {
    pub count: u32,
    pub last: u64,
}

/// 一次非首选纠正记一级证据:主动绕过首选说明原排序确实不合用户习惯。
/// 永久污染由三件事兜住:误选立刻撤回、反复越过每次减一、六周半衰期。
const CORRECTION_WEIGHT: f64 = 1.0;

impl Corrected {
    /// `half_life` 天前的纠正权重减半。默认六周,可配置。
    pub(crate) fn level(&self, now: u64, half_life: f64) -> f64 {
        if self.count == 0 || half_life <= 0.0 {
            return 0.0;
        }
        let days = elapsed_days(self.last, now);
        CORRECTION_WEIGHT * f64::from(self.count) * 0.5f64.powf(days / half_life)
    }
}

pub(crate) fn is_context_han(ch: char) -> bool {
    matches!(ch as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0x20000..=0x323af)
}

pub(crate) fn fragment_context(context: &str) -> Option<[char; 2]> {
    let mut tail = context.chars().rev();
    let right = tail.next().filter(|&ch| is_context_han(ch))?;
    let left = tail.next().filter(|&ch| is_context_han(ch))?;
    Some([left, right])
}

/// 组级打字习惯的左邻三态:外层 `None` 表示左邻无从判断(标点、字母或不足两个
/// 汉字结尾),习惯不外推到没看清的语境;`Some(None)` 是真句首(空左邻);
/// `Some(Some(pair))` 是两个汉字左邻。习惯减价是用户「读法习惯」的泛化,
/// 标点结尾不等于句首——这正是作用域存在的意义。
pub(crate) fn group_scope(context: &str) -> Option<Option<[char; 2]>> {
    if context.is_empty() {
        Some(None)
    } else {
        fragment_context(context).map(Some)
    }
}

/// 原样击键记忆的一条:某个击键串上屏过的词。
#[derive(Clone)]
pub(crate) struct RawEntry {
    pub word: String,
    pub memory: Memory,
    /// 见过这次原样选择的左邻;`None` 表示旧档案,不限作用域。集合里的
    /// `None` 表示上屏时左邻不足两个汉字(句首)。与 `fragment_contexts` 同构:
    /// 击键串相同但语境无关的选择,不该把分带到没见过的语境里。
    pub contexts: Option<BTreeSet<Option<[char; 2]>>>,
}

#[derive(Clone)]
pub(crate) struct WordEntry {
    pub word: String,
    pub memory: Memory,
    /// 最近一次误选的时刻;`None` 表示没有误选记录。
    pub miss: Option<u64>,
    /// 非首选位置被主动选中的次数,与曝光分开。
    pub corrected: Corrected,
    /// 仅分段选过时,只在见过的组合左邻给读音词加分。旧档案和独立选词不受限。
    pub fragment_contexts: Option<BTreeSet<[char; 2]>>,
}

impl WordEntry {
    /// 打分用的有效层级:曝光记忆 + 纠正证据(按半衰期衰减)。
    pub(crate) fn level(&self, now: u64, half_life: f64) -> f64 {
        let level = self.memory.level(now) + self.corrected.level(now, half_life);
        if self.memory.uses <= 1 {
            level.min(PROMOTE_LEVEL.next_down())
        } else {
            level
        }
    }
}

pub(crate) struct RecentPick {
    pub word: String,
    pub display: String,
    pub key: String,
    pub spans: Vec<(usize, usize)>,
    pub exact: bool,
    pub trusted: bool,
    pub at: u64,
}

/// 用户明确提交的英文词,按大小写保留最近一次提交的规范拼写。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnglishEntry {
    pub word: String,
    pub key: String,
    pub uses: u32,
    pub confirmations: u32,
    pub last: u64,
}

pub(crate) fn is_english_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && word
            .split(['\'', '-', '_'])
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[derive(Default)]
pub struct UserDict {
    /// 本实例的来源账本。
    ///
    /// 来源只属于这一个词库实例:两次加载、两个会话各自看见自己的手动/
    /// 自动/隔离记录,不会互相过滤或互相解锁。没有登记来源的事实默认
    /// **不可导出**;新建实例的直接写入是显式管理维护,导入时会补登记。
    origin: user_io::OriginIndex,
    /// 学习键 → 词条。
    words: HashMap<String, Vec<WordEntry>>,
    /// 首字母变体(见 [`variants`]) → 学习键。查询按单元的首字母直接命中,不扫描。
    by_initials: HashMap<String, Vec<String>>,
    /// 各变体的音节前缀(以隔音符结尾)。判断「能否接更长的用户词」时查这里。
    prefixes: HashSet<String>,
    /// 读音词条总数。
    count: usize,
    /// 击键串(小写、无隔音符)→ 上屏过的词。只在击键串逐字相同时命中,不经读音。
    raw: HashMap<String, Vec<RawEntry>>,
    /// 同方案、同实际击键的首页名额,仅在误选可回退的会话窗口内有效。
    recent: HashMap<&'static str, HashMap<String, RecentPick>>,
    english: BTreeMap<String, EnglishEntry>,
    /// 前词 → 后词 → 记忆。只记相邻词对。
    transitions: HashMap<String, HashMap<String, Memory>>,
    /// 词 → 最完整的拼音学习键;下一词联想用它把已学词还原成可匹配的拼音。
    word_keys: HashMap<String, String>,
    /// 学习键 → 置顶词(用户手动置顶,不属于学习)。
    pinned: HashMap<String, String>,
    /// 纠正证据的半衰期(天)。一次纠正默认 42 天后权重减半。
    correction_half_life: f64,
    /// 打字习惯:模糊组与快捷词抑制。
    typing: Typing,
    /// 内容每次变化自增;解码器据此与时钟一起判断前缀图是否仍有效。
    rev: u64,
}

/// 学习键的首字母变体:每个音节取首字母;zh/ch/sh 另取两字母。
/// 查询时每个单元只取一种形式(见 `Lexicon` 的 `initials_of`),所以这里把键的每种形式都建好。
fn variants(key: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    for (index, part) in key.split('\'').enumerate() {
        let Some(first) = part.get(..1) else {
            return Vec::new();
        };
        let mut options = vec![first];
        if matches!(part.get(..2), Some("zh" | "ch" | "sh")) {
            options.push(&part[..2]);
        }
        out = out
            .iter()
            .flat_map(|head| {
                options.iter().map(move |option| {
                    if index == 0 {
                        option.to_string()
                    } else {
                        format!("{head}'{option}")
                    }
                })
            })
            .collect();
    }
    out.sort();
    out.dedup();
    out
}

#[path = "user_io.rs"]
mod user_io;
#[path = "user_learn.rs"]
mod user_learn;

/// 单条词序记忆的加分;与 [`UserDict::transition_bonus`] 同一口径。
pub(crate) use user_learn::{TRANSITION_BONUS_MAX, transition_step_gain};
