//! E2E 场景规格:每个场景列出「它可能怎么坏」。分阶段推进,阶段末逐条断言。
//! 全部基于内置迷你词库;主词典质量与性能探针见 [`probes`]。
//!
//! 场景写成表:一行一个场景,阶段用产品按键脚本语法。这样加一个场景只动一行,
//! 同类检查(首选/包含/上屏/模式)不会再因为 Rust 嵌套而各写四行。
//!
//! 按键脚本:字母数字与标点照打;`<space>` `<enter>` `<esc>` `<back>` `<del>`
//! `<home>` `<left>` `<right>` `<pgup>` `<pgdn>` `<shift>` `<segl>` `<segr>`
//! `<segbs>` `<segdel>` 是功能键。`pick=候选` 前缀表示先按文本把高亮移过去。
//!
//! 断言(逗号分隔):`top=` `has=` `no=` `cands=a|b` `raw=` `cursor=` `nocomp`
//! `nocommits` `commits=a|b` `mode=chinese|english|…` `pass` `hint=文本:注音`
//! `user=键:词` `group=组:次数`。

use lueying_core::{Key, Mode};

pub struct Scenario {
    pub name: &'static str,
    /// 该场景显式关闭自动模糊音(`config.toml` 的 `fuzzy = "off"`)。
    pub fuzzy_off: bool,
    /// 场景开始时打开全角模式。
    pub fullwidth: bool,
    pub stages: Vec<Stage>,
}

pub struct Stage {
    pub keys: Vec<Key>,
    pub checks: Vec<Check>,
    /// 按文本把高亮移到该候选后再按 `keys`。场景 DSL 写不出动态下标,
    /// 首页候选数变化时用文本定位比硬编码第几位稳。
    pub select: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// 从上一阶段末到本阶段末,按序上屏的文本。
    Commits(Vec<String>),
    /// 全程无上屏。
    NoCommits,
    Top(String),
    Contains(String),
    NotContains(String),
    /// 候选列表(精确)。
    Cands(Vec<String>),
    /// 组合原文。
    Raw(String),
    /// 组合光标在原始串里的字节位置。
    Cursor(usize),
    NoComp,
    /// 模式序列(含初始 Chinese)。
    ModeSeq(Vec<Mode>),
    /// 至少一个直通事件。
    Passthrough,
    /// 指定候选带注音提示。
    Hint {
        text: String,
        hint: String,
    },
    /// 用户词库里已有这个「音节键 → 词」。
    UserHas {
        key: &'static str,
        word: &'static str,
    },
    /// 某模糊组的有效学习次数至少为 `min`。
    GroupAtLeast {
        group: &'static str,
        min: u32,
    },
}

/// 场景配置位。
const PLAIN: u8 = 0;
const OFF: u8 = 1;
const WIDE: u8 = 2;

/// 场景表:`(名字, 配置, 阶段)`。
type Row = (&'static str, u8, &'static [&'static str]);

static TABLE: &[Row] = &[
    (
        "全拼词组+空格上屏",
        PLAIN,
        &[
            "nihao @ top=你好, nocommits",
            "<space> @ commits=你好, nocomp",
        ],
    ),
    (
        "整句贪心转换",
        PLAIN,
        &["jintiantianqihenhao", "<space> @ commits=今天天气很好"],
    ),
    (
        "简拼 nh→你好",
        PLAIN,
        &["nh @ top=你好", "<space> @ commits=你好"],
    ),
    (
        "零声母简拼 eqh→而且还",
        PLAIN,
        &["eqh @ top=而且还", "<space> @ commits=而且还"],
    ),
    (
        "ü 写作 ue:lue/nue 兼容",
        PLAIN,
        &[
            "lue @ top=略",
            "<space> @ commits=略, user=lve:略, nocomp",
            "nue @ top=虐",
            "<space> @ commits=虐, nocomp",
        ],
    ),
    (
        "隔音符消歧 xi'an→西安",
        PLAIN,
        &["xi'an @ top=西安", "<space> @ commits=西安"],
    ),
    (
        "无隔音 xian→现",
        PLAIN,
        &["xian @ has=西安", "<space> @ commits=现"],
    ),
    (
        "整词 xianzai→现在",
        PLAIN,
        &["xianzai", "<space> @ commits=现在"],
    ),
    (
        "Backspace逐字母回删",
        PLAIN,
        &[
            "nihao<back> @ raw=niha",
            "<back><back> @ raw=ni",
            "<space> @ commits=你, nocomp",
        ],
    ),
    (
        "Ctrl+Backspace/方向键按音节编辑",
        PLAIN,
        &[
            "nihaoma @ raw=nihaoma, cursor=7",
            "<segbs> @ raw=nihao, cursor=5",
            "<segl> @ cursor=2",
            "<segl> @ cursor=0",
            "<segr> @ cursor=2",
            "<segdel> @ raw=ni, cursor=2",
            "<segdel> @ raw=ni",
            "<esc> @ nocomp",
            "xi'an @ raw=xi'an",
            "<segbs> @ raw=xi, cursor=2",
        ],
    ),
    (
        "空组合态Backspace直通",
        PLAIN,
        &["<back> @ pass, nocommits, nocomp"],
    ),
    (
        "Enter上屏原文",
        PLAIN,
        &["nihao", "<enter> @ commits=nihao, nocomp"],
    ),
    (
        "Esc清空后重新起组",
        PLAIN,
        &[
            "nihao",
            "<esc> @ nocomp, nocommits",
            "wo",
            "<space> @ commits=我",
        ],
    ),
    ("数字选词", PLAIN, &["wo @ top=我", "2 @ commits=握"]),
    ("翻页后选词", PLAIN, &["yi<pgdn>", "1 @ commits=易"]),
    (
        "Shift切英文直通",
        PLAIN,
        &[
            "<shift> @ mode=chinese|english",
            "a, @ pass, nocommits",
            "<shift> @ mode=chinese|english|chinese",
        ],
    ),
    (
        "组合中Shift原样上屏再切英",
        PLAIN,
        &["nihao", "<shift> @ commits=nihao, mode=chinese|english"],
    ),
    (
        "组合中标点=上屏首选+全角标点",
        PLAIN,
        &["nihao", ", @ commits=你好|，"],
    ),
    (
        "中文标点全表(含引号交替)",
        PLAIN,
        &[
            ",.!?;:()<>[]{}$^_\\`~|\"\"'' @ commits=，|。|！|？|；|：|（|）|《|》|【|】|「|」|￥|……|——|、|·|～|｜|“|”|‘|’",
        ],
    ),
    (
        "全角模式:英文/数字/空格/标点",
        WIDE,
        &[
            "<shift> @ mode=chinese|english",
            "a @ commits=ａ",
            "3 @ commits=３",
            "<space> @ commits=　",
            ". @ commits=．",
            "; @ commits=；",
            "/ @ commits=／",
            "<shift> @ mode=chinese|english|chinese",
            "1 @ commits=１",
            // 全角数字后仍是小数点形态,不写成中文句号。
            ". @ commits=．",
            "A @ commits=Ａ",
            "<space> @ commits=　",
            // 中文标点优先于全角 ASCII:句号仍是「。」。
            ". @ commits=。",
        ],
    ),
    (
        "数字后的句号保持半角",
        PLAIN,
        &[
            "3 @ pass, nocommits",
            // 数字后的第一个句点按小数点直通;之后的句点恢复中文句号。
            ". @ pass, nocommits",
            ". @ commits=。",
        ],
    ),
    ("英文态标点直通", PLAIN, &["<shift>", ", @ pass, nocommits"]),
    (
        "选词学习提频",
        PLAIN,
        &[
            "shi @ top=是",
            "2 @ commits=事",
            // 非首选位置主动选中一次即记一级纠正证据,下一次回到首位。
            "shi @ top=事",
            "<space> @ commits=事",
        ],
    ),
    (
        "前缀词逐段上屏",
        PLAIN,
        &[
            "jintiantianqi @ top=今天天气",
            // 整句备选先占首页,前缀词「今天」排在它们之后;按文本定位,
            // 不绑定首页候选数。
            "pick=今天 <space> @ commits=今天, raw=tianqi",
            "<space> @ commits=天气, nocomp",
        ],
    ),
    (
        "非法起始字母不崩溃",
        PLAIN,
        &["i @ raw=i, cands=", "<esc> @ nocomp"],
    ),
    (
        "Home+Delete逐字母前删",
        PLAIN,
        &["jintian<home><del> @ raw=intian"],
    ),
    (
        "默认自动模糊:弱精确 si 保留纠错首位及精确候选",
        PLAIN,
        &["si @ top=是, has=四"],
    ),
    (
        "默认自动模糊:shi首选是且含四",
        PLAIN,
        &["shi @ top=是, has=四"],
    ),
    ("显式关闭模糊:si不含是", OFF, &["si @ top=四, no=是"]),
    (
        "学习覆盖:si选非首选四后首选四",
        PLAIN,
        &[
            "si @ top=是, has=四",
            "pick=四 <space> @ commits=四",
            // 同键在非首选位置选过一次,纠正证据把「四」带回首位。
            "si @ top=四",
            "<space> @ commits=四",
            "si @ top=四",
        ],
    ),
    (
        "英文同键:一次点选不改变中文默认首位",
        PLAIN,
        &[
            "bin @ top=斌, has=bin",
            "2 @ commits=bin",
            "bin @ top=斌, has=bin",
            "<space> @ commits=斌",
        ],
    ),
    (
        "简拼首字母模糊:lh→你好",
        PLAIN,
        &["lh @ top=你好", "<space> @ commits=你好"],
    ),
    (
        "整句模糊:zongguo→中国",
        PLAIN,
        &["zongguo @ top=中国", "<space> @ commits=中国"],
    ),
    ("模糊候选带注音", PLAIN, &["si @ hint=是:shi"]),
    (
        "相邻键纠正:nihap→你好",
        PLAIN,
        &[
            "nihap @ top=你好, hint=你好:纠自 ni hao",
            "<space> @ commits=你好, user=ni'hao:你好",
        ],
    ),
    (
        "相邻字母调换纠正:hoa→好",
        PLAIN,
        &[
            "hoa @ top=好, hint=好:纠自 hao",
            "<space> @ commits=好, user=hao:好",
        ],
    ),
    (
        "组级学习:同一模糊组连续选择计数",
        PLAIN,
        &[
            "zongguo @ top=中国",
            "<space> @ commits=中国",
            "zongguo @ top=中国",
            "<space> @ commits=中国",
            "zongguo @ top=中国",
            "<space> @ commits=中国",
            "zongguo @ group=zcs:3",
        ],
    ),
    (
        "长简拼 zhrmghg→中华人民共和国",
        PLAIN,
        &[
            "zhrmghg @ top=中华人民共和国",
            "<space> @ commits=中华人民共和国",
        ],
    ),
    (
        "长输入不截断",
        PLAIN,
        &[
            "gaodewohaihuaiyishibushizijidacuoguanjiancile @ raw=gaodewohaihuaiyishibushizijidacuoguanjiancile",
        ],
    ),
    (
        "方向键逐字母移动+回删",
        PLAIN,
        &["nihao<left> @ raw=nihao", "<back> @ raw=niho"],
    ),
];

/// 场景阶段:键盘脚本 + 断言。
fn stage_spec(spec: &'static str) -> Stage {
    let (left, right) = spec.split_once('@').unwrap_or((spec, ""));
    let left = left.trim_matches(' ');
    let (select, keys) = match left.strip_prefix("pick=") {
        Some(rest) => match rest.split_once(' ') {
            Some((text, keys)) => (Some(text), keys),
            None => (Some(rest), ""),
        },
        None => (None, left),
    };
    Stage {
        keys: parse_keys(keys),
        checks: parse_checks(right),
        select,
    }
}

/// 一个字符对应的场景按键:字母保留大小写(全角场景要验大写),数字走数字键,
/// 其余按标点键。语料里的产品翻译另见 [`crate::typing::key_of`]。
fn scenario_key(c: char) -> Key {
    match c {
        'a'..='z' | 'A'..='Z' => Key::Letter(c),
        '0'..='9' => Key::Digit(c as u8 - b'0'),
        c => Key::Punct(c),
    }
}

fn parse_keys(spec: &str) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut rest = spec.trim_matches(' ');
    while let Some(c) = rest.chars().next() {
        if c == '<'
            && let Some(end) = rest.find('>')
            && let Some(key) = special(&rest[1..end])
        {
            keys.push(key);
            rest = &rest[end + 1..];
            continue;
        }
        keys.push(scenario_key(c));
        rest = &rest[c.len_utf8()..];
    }
    keys
}

/// `<功能键>` 名单;与服务端键位同名。`<` 后面不是已知名字时按标点处理。
fn special(name: &str) -> Option<Key> {
    Some(match name {
        "space" => Key::Space,
        "enter" => Key::Enter,
        "esc" => Key::Esc,
        "back" => Key::Backspace,
        "del" => Key::Delete,
        "home" => Key::Home,
        "end" => Key::End,
        "left" => Key::Left,
        "right" => Key::Right,
        "up" => Key::Up,
        "down" => Key::Down,
        "pgup" => Key::PageUp,
        "pgdn" => Key::PageDown,
        "shift" => Key::Shift,
        "segl" => Key::SegmentLeft,
        "segr" => Key::SegmentRight,
        "segbs" => Key::SegmentBackspace,
        "segdel" => Key::SegmentDelete,
        _ => return None,
    })
}

fn parse_checks(spec: &'static str) -> Vec<Check> {
    spec.split(',')
        .map(|token| token.trim_matches(' '))
        .filter(|token| !token.is_empty())
        .map(parse_check)
        .collect()
}

/// 原文或列表:`a|b|c`。
fn list(payload: &str) -> Vec<String> {
    payload
        .split('|')
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn pair(payload: &'static str, token: &str) -> (&'static str, &'static str) {
    payload
        .split_once(':')
        .unwrap_or_else(|| panic!("{token} 需要 值:值,得到 {payload:?}"))
}

fn parse_check(token: &'static str) -> Check {
    let (kind, payload) = match token.split_once('=') {
        // 只去 ASCII 空格:全角空格(`　`)是场景要验的上屏内容。
        Some((kind, payload)) => (kind.trim_matches(' '), payload.trim_matches(' ')),
        None => (token, ""),
    };
    match kind {
        "top" => Check::Top(payload.into()),
        "has" => Check::Contains(payload.into()),
        "no" => Check::NotContains(payload.into()),
        "cands" => Check::Cands(list(payload)),
        "raw" => Check::Raw(payload.into()),
        "cursor" => Check::Cursor(
            payload
                .parse()
                .unwrap_or_else(|_| panic!("cursor={payload}")),
        ),
        "nocomp" => Check::NoComp,
        "nocommits" => Check::NoCommits,
        "commits" => Check::Commits(list(payload)),
        "pass" => Check::Passthrough,
        "mode" => Check::ModeSeq(
            payload
                .split('|')
                .map(|name| match name {
                    "chinese" => Mode::Chinese,
                    "english" => Mode::English,
                    other => panic!("未知模式 {other:?}"),
                })
                .collect(),
        ),
        "hint" => {
            let (text, hint) = pair(payload, "hint=");
            Check::Hint {
                text: text.into(),
                hint: hint.into(),
            }
        }
        "user" => {
            let (key, word) = pair(payload, "user=");
            Check::UserHas { key, word }
        }
        "group" => {
            let (group, min) = pair(payload, "group=");
            Check::GroupAtLeast {
                group,
                min: min.parse().unwrap_or_else(|_| panic!("group 次数 {min:?}")),
            }
        }
        other => panic!("未知断言 {other:?}"),
    }
}

fn scenario(row: &Row) -> Scenario {
    let &(name, flags, stages) = row;
    Scenario {
        name,
        fuzzy_off: flags & OFF != 0,
        fullwidth: flags & WIDE != 0,
        stages: stages.iter().map(|spec| stage_spec(spec)).collect(),
    }
}

pub fn scenarios() -> Vec<Scenario> {
    TABLE.iter().map(scenario).collect()
}

/// 主词典质量探针的执行方式。
///
/// `Top` 只用于高频、基本无歧义的词；同音词都成立时用 `Contains`,
/// 只证明词典能给出这个词,不把某个产品偏好当客观事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeKind {
    Top,
    Contains,
}

pub struct Probe {
    pub input: &'static str,
    pub expected: &'static str,
    pub kind: ProbeKind,
    /// 为什么用这个断言；也是以后改探针时的依据。
    pub note: &'static str,
}

impl Probe {
    const fn top(input: &'static str, expected: &'static str, note: &'static str) -> Self {
        Self {
            input,
            expected,
            kind: ProbeKind::Top,
            note,
        }
    }

    const fn contains(input: &'static str, expected: &'static str, note: &'static str) -> Self {
        Self {
            input,
            expected,
            kind: ProbeKind::Contains,
            note,
        }
    }
}

/// 主词典质量探针：只验证词能出来；有歧义时不规定必须总第一。
/// 设计说明见 `docs/benchmark-design.md`。
pub fn probes() -> Vec<Probe> {
    vec![
        Probe::top("nihao", "你好", "高频整词"),
        // 少打末音节最后一个字母：没有精确整词时补全，主词典也要能首选整词。
        Probe::top("dianna", "电脑", "末音节补全行为"),
        Probe::top("xiexie", "谢谢", "高频整词"),
        Probe::top("zhongguo", "中国", "高频整词"),
        Probe::top("women", "我们", "高频整词"),
        Probe::top("xianzai", "现在", "高频整词"),
        Probe::top("diannao", "电脑", "高频整词"),
        Probe::top("gongzuo", "工作", "高频整词"),
        Probe::top("shangban", "上班", "高频整词"),
        Probe::top("xuexi", "学习", "高频整词"),
        Probe::top("jintian", "今天", "高频整词"),
        Probe::top("tianqi", "天气", "高频整词"),
        // 口语读音 zhei/nei：缺异读会落到「贼个」等碎切。
        Probe::top("zheige", "这个", "口语异读"),
        Probe::top("neige", "那个", "口语异读"),
        Probe::top("zheixie", "这些", "口语异读"),
        Probe::top("shima", "是吗", "高频整词"),
        Probe::top("neng", "能", "高频单字"),
        Probe::top("deng", "等", "高频单字"),
        // 同音词都成立：只查词存在，不判谁第一。
        Probe::contains("shijian", "时间", "时间/实践/事件在不同上下文都成立"),
        Probe::contains("shide", "是的", "是的/使得都常用"),
        Probe::contains("nanshen", "男神", "男神/男生都成立；男生词频更高"),
        Probe::contains("wasai", "哇塞", "哇塞/哇噻只是写法不同"),
        Probe::contains("di", "第", "第/地/低/的 都成立"),
        Probe::contains("yue", "月", "月/约/越 都成立"),
        Probe::contains("rui", "睿", "睿/瑞/锐都成立"),
        // 不把 zhonghe 当 top-1 门禁：「中和」和更常用的模糊词「综合」都成立。
        // 若产品要锁精确读音优先，应先改策略，再用带上下文的真实用例验收。
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_parses_every_row() {
        assert_eq!(scenarios().len(), TABLE.len());
        // 场景里没有空阶段:空按键又没有断言的行是写漏了。
        for scenario in scenarios() {
            assert!(!scenario.stages.is_empty(), "{}", scenario.name);
            for stage in &scenario.stages {
                assert!(
                    !stage.keys.is_empty() || !stage.checks.is_empty(),
                    "{} 有空阶段",
                    scenario.name
                );
            }
        }
    }

    #[test]
    fn key_script_maps_to_product_keys() {
        assert_eq!(
            parse_keys("ni'hao<space>"),
            vec![
                Key::Letter('n'),
                Key::Letter('i'),
                Key::Punct('\''),
                Key::Letter('h'),
                Key::Letter('a'),
                Key::Letter('o'),
                Key::Space,
            ]
        );
        // 大写保留:全角场景要验大小写。
        assert_eq!(parse_keys("A1"), vec![Key::Letter('A'), Key::Digit(1)]);
        // 尖括号本身就是标点,不是功能键。
        assert_eq!(parse_keys("<>"), vec![Key::Punct('<'), Key::Punct('>')]);
    }
}
