//! 面板几何与截断的属性/不变量测试。
//!
//! 失败时打印输入,方便收缩到最短反例;伪随机数确定性,失败可复现。
//! 这里只碰公开的布局函数与 [`Measure`] 的两种实现,不复制实现细节——
//! 唯一的例外是 `ellipsize` 的旧逐簇实现,它作为对照 oracle 留在这里:
//! 二分版必须逐字给出同一份输出。

use std::cell::Cell;

use unicode_segmentation::UnicodeSegmentation;

use super::*;

/// 确定性伪随机数,失败可复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// 一次测宽都记账的测宽器:用来验证二分版的测宽次数确实是 `O(log g)`。
struct Counting<'a> {
    inner: &'a dyn Measure,
    calls: Cell<usize>,
}

impl<'a> Counting<'a> {
    fn new(inner: &'a dyn Measure) -> Self {
        Self {
            inner,
            calls: Cell::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.get()
    }
}

impl Measure for Counting<'_> {
    fn width(&self, text: &str, size: f32) -> f32 {
        self.calls.set(self.calls.get() + 1);
        self.inner.width(text, size)
    }
}

/// 单调但不可加的测宽:字符数与 grapheme 数各自加权。真实字体也这样,
/// 两版截断必须同样处理。
struct Weighted {
    per_char: f32,
    per_cluster: f32,
}

impl Measure for Weighted {
    fn width(&self, text: &str, size: f32) -> f32 {
        let chars = text.chars().count() as f32;
        let clusters = text.graphemes(true).count() as f32;
        size * (chars * self.per_char + clusters * self.per_cluster)
    }
}

fn estimate() -> &'static Estimate {
    &Estimate
}

#[test]
fn page_bounds_stays_inside_the_list_and_pages_tile_it() {
    for len in 0..=20 {
        for page_size in 0..=8 {
            let ps = page_size.max(1);
            let len: usize = len;
            let ps: usize = ps;
            let pages = len.div_ceil(ps).max(1);
            for page in 0..=6 {
                let range = page_bounds(page, page_size, len);
                assert!(range.start <= range.end, "区间不能反");
                assert!(range.end <= len, "页尾不能越过候选总数");
                assert!(
                    range.len() <= ps,
                    "一页不能超过 page_size:{range:?} ps={ps} len={len}"
                );
                if len > 0 {
                    assert!(range.start < len, "非空列表的页起点在列表内");
                    assert!(!range.is_empty(), "非空列表的合法页不能是空区间");
                } else {
                    assert!(range.is_empty());
                }
                // 越界页号收进最后一页。
                if page + 1 >= pages {
                    assert_eq!(range, page_bounds(pages - 1, page_size, len));
                }
            }
        }
    }
    // 相邻页首尾相接、正好铺满整个列表。
    for len in 1..=20usize {
        for page_size in 1..=8usize {
            let pages = len.div_ceil(page_size);
            let mut next = 0;
            for page in 0..pages {
                let range = page_bounds(page, page_size, len);
                assert_eq!(range.start, next, "第 {page} 页起点接着上一页:len={len}");
                next = range.end;
            }
            assert_eq!(next, len, "最后一页要盖住列表末尾");
        }
    }
}

#[test]
fn page_bounds_saturates_at_the_usize_boundary() {
    // 反例:total = usize::MAX、page_size = usize::MAX - 1、page = 1 时
    // `start + ps` 溢出;饱和加法给出最后一页而不是 panic。
    assert_eq!(
        page_bounds(1, usize::MAX - 1, usize::MAX),
        (usize::MAX - 1)..usize::MAX
    );
    assert_eq!(page_bounds(0, usize::MAX, usize::MAX), 0..usize::MAX);
    // ceil(MAX / (MAX / 2)) = 3 页;第 3 页越界,收进第 2 页(只剩最后一格)。
    assert_eq!(page_bounds(3, usize::MAX / 2, usize::MAX).len(), 1);
    assert_eq!(
        page_bounds(1, usize::MAX / 2, usize::MAX).len(),
        usize::MAX / 2
    );
    assert_eq!(page_bounds(usize::MAX, usize::MAX, 0), 0..0);
    assert_eq!(
        page_bounds(usize::MAX, 1, usize::MAX),
        (usize::MAX - 1)..usize::MAX
    );
    assert_eq!(page_bounds(1, usize::MAX - 1, 0), 0..0);
    // page_size = 0 按 1 算:每页至少一条,不能除零。
    assert_eq!(page_bounds(2, 0, 5), 2..3);
}

#[test]
fn page_bounds_holds_for_random_sizes() {
    let mut rng = Rng::new(0x9a9e);
    for _ in 0..500 {
        let len = rng.below(64);
        let page_size = rng.below(12);
        let page = rng.below(12);
        let range = page_bounds(page, page_size, len);
        assert!(range.start <= range.end && range.end <= len);
        assert!(range.len() <= page_size.max(1));
        assert_eq!(
            page_bounds(page, page_size, len),
            page_bounds(page, page_size, len),
            "同一输入同一结果"
        );
    }
}

/// 一组确定性的候选文本;长短混合,踩到单格与跨格两种排布。
fn texts(len: usize) -> Vec<String> {
    const WORDS: [&str; 6] = ["一", "掠影", "曾在夜色中捕捉微光", "飞", "回声", "空"];
    (0..len)
        .map(|index| WORDS[index % WORDS.len()].to_string())
        .collect()
}

/// 当前高亮在屏幕里可见:棋盘窗口含它。
fn visible(layout: &GridLayout, highlight: usize, offset: usize) -> bool {
    layout.window(offset).contains(&highlight)
}

#[test]
fn grid_windows_are_aligned_and_keep_the_highlight_visible() {
    for len in 0..=40 {
        let words = texts(len);
        let layout = GridLayout::new(words.iter().map(String::as_str));
        for offset in 0..=len {
            let window = layout.window(offset);
            let context = format!("len={len} offset={offset} window={window:?}");
            assert!(window.start <= window.end, "{context}");
            assert!(window.end <= len, "{context}");
            if len > 0 {
                assert!(!window.is_empty(), "{context}");
                assert!(window.start <= offset, "{context}");
            }
            // 窗口起点是整行起点:从起点再取一次,还是同一屏。
            assert_eq!(
                layout.window(window.start).start,
                window.start,
                "起点未对齐:{context}"
            );
            // 滚动条口径:len 是总行数,cap 是一屏行数。
            let scroll = layout.scroll(offset);
            assert_eq!(scroll.len, layout.row_count(), "{context}");
            assert_eq!(scroll.cap, GRID_ROWS, "{context}");
        }
        // 打开棋盘时高亮落在视口里。
        for highlight in 0..len {
            let offset = layout.centered_offset(highlight);
            assert!(
                visible(&layout, highlight, offset),
                "len={len} highlight={highlight} offset={offset}"
            );
        }
    }
}

#[test]
fn grid_step_never_moves_against_the_key_and_stays_visible() {
    let mut rng = Rng::new(0x51de);
    for _ in 0..400 {
        let len = 1 + rng.below(64);
        let words = texts(len);
        let layout = GridLayout::new(words.iter().map(String::as_str));
        let highlight = rng.below(len);
        let offset = layout.offset_at_row(rng.below(layout.row_count()));
        let started_visible = visible(&layout, highlight, offset);
        for (dc, dr) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let out = layout.step(highlight, offset, dc, dr);
            assert!(out.highlight < len, "高亮越界: len={len} {out:?}");
            // 输出起点是整行起点。
            assert_eq!(layout.window(out.scroll).start, out.scroll, "起点未对齐");
            // 高亮原本在屏里,移动后也必须还在屏里。
            if started_visible {
                assert!(
                    visible(&layout, out.highlight, out.scroll),
                    "滚出屏幕: len={len} highlight={highlight} offset={offset} dc={dc} dr={dr} -> {out:?}"
                );
            }
            if out.highlight == highlight {
                continue;
            }
            if dc > 0 {
                assert!(out.highlight > highlight, "右移要高亮变大");
            }
            if dc < 0 {
                assert!(out.highlight < highlight, "左移要高亮变小");
            }
            if dr > 0 {
                assert!(out.highlight > highlight, "下移要高亮变大");
            }
            if dr < 0 {
                assert!(out.highlight < highlight, "上移要高亮变小");
            }
            // 左右是逐条移动;上下是换行,允许跨格后跳过一段。
            if dc != 0 {
                assert_eq!(out.highlight.abs_diff(highlight), 1);
            }
        }
        // 翻页只推整屏行数,起点仍是整行起点。
        for delta in [-2, -1, 1, 2] {
            let page = layout.page_offset(offset, delta);
            assert_eq!(layout.window(page).start, page, "翻页起点未对齐");
            assert!(page <= len);
        }
    }
}

#[test]
fn grid_anchor_round_trips_within_the_window() {
    let mut rng = Rng::new(0xa11c);
    for _ in 0..300 {
        let len = 1 + rng.below(64);
        let words = texts(len);
        let layout = GridLayout::new(words.iter().map(String::as_str));
        let offset = layout.offset_at_row(rng.below(layout.row_count()));
        let highlight = rng.below(len);
        let Some(anchor) = layout.anchor(offset, highlight) else {
            continue;
        };
        let window = layout.window(offset);
        let landed = layout.at_anchor(offset, anchor);
        assert!(
            landed.is_some_and(|index| window.contains(&index)),
            "锚点落回原窗口: len={len} offset={offset} highlight={highlight} {anchor:?}"
        );
    }
}

/// 旧的逐簇试宽实现:留作对照 oracle,二分版必须逐字相同。
fn ellipsize_linear(text: &str, max_width: f32, size: f32, measure: &dyn Measure) -> String {
    if measure.width(text, size) <= max_width {
        return text.to_string();
    }
    const MARKER: &str = "…";
    if measure.width(MARKER, size) > max_width {
        return String::new();
    }
    let ends: Vec<_> = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let count = ends.len() - 1;
    let mut shown = MARKER.to_string();
    let mut trial = String::new();
    let mut fits = |head: usize, tail: usize| {
        trial.clear();
        trial.push_str(&text[..ends[head]]);
        trial.push_str(MARKER);
        trial.push_str(&text[ends[count - tail]..]);
        if measure.width(&trial, size) > max_width {
            return false;
        }
        std::mem::swap(&mut shown, &mut trial);
        true
    };
    if count > 2 && fits(1, 1) {
        let (mut head, mut tail) = (1, 1);
        while head + tail + 1 < count {
            let prefer_head = head <= tail;
            if prefer_head && fits(head + 1, tail) {
                head += 1;
            } else if fits(head, tail + 1) {
                tail += 1;
            } else if !prefer_head && fits(head + 1, tail) {
                head += 1;
            } else {
                break;
            }
        }
    } else if count > 1 && !fits(1, 0) {
        fits(0, 1);
    }
    shown
}

/// 小于一个全角字的簇宽度,给随机的截断宽度制造大量边界情况。
const ATOMS: [&str; 10] = [
    "a",
    "W",
    "7",
    ";",
    "中",
    "，",
    "e\u{0301}\u{0301}",
    "👩\u{200d}💻",
    "🇨🇳",
    "ｱ",
];

fn random_text(rng: &mut Rng, max_atoms: usize) -> String {
    let len = rng.below(max_atoms + 1);
    (0..len).map(|_| ATOMS[rng.below(ATOMS.len())]).collect()
}

/// 截断宽度直接取候选渲染宽度的附近值,才能踩到「刚好放得下」。
fn boundary_widths(text: &str, measure: &dyn Measure, rng: &mut Rng) -> Vec<f32> {
    let clusters: Vec<&str> = text.graphemes(true).collect();
    let mut out = Vec::new();
    for size in [1.0f32, 1.5] {
        let full = measure.width(text, size);
        for step in [0.0, 0.25, 0.5, 1.0, 2.0, 3.7] {
            out.push(full - step * size);
            out.push(full + step * size);
        }
        // 某个「头 + … + 尾」渲染的精确宽度:取舍的临界点就在这里。
        for _ in 0..4 {
            if clusters.is_empty() {
                break;
            }
            let head = rng.below(clusters.len() + 1);
            let tail = rng.below(clusters.len() + 1);
            let trial = format!(
                "{}…{}",
                clusters[..head].concat(),
                clusters[clusters.len() - tail..].concat()
            );
            let width = measure.width(&trial, size);
            out.push(width);
            out.push(width - 0.01 * size);
        }
        for _ in 0..3 {
            out.push(rng.below(40) as f32 * 0.25 * size);
        }
    }
    out
}

#[test]
fn ellipsize_matches_the_linear_oracle_on_hand_picked_cases() {
    let tricky = format!("aaaa{}", "中".repeat(10));
    let cases = [
        ("", 5.0, 1.0),
        ("甲", 5.0, 1.0),
        ("甲乙", 5.0, 1.0),
        ("甲乙丙", 5.0, 1.0),
        ("甲乙丙丁戊己庚辛", 5.0, 1.0),
        ("甲乙丙丁戊己庚辛", 8.0, 1.0),
        ("e\u{0301}\u{0301}e\u{0301}\u{0301}", 5.0, 1.0),
        ("e\u{0301}中间长内容👩\u{200d}💻", 6.0, 1.0),
        // 头宽尾窄:旧实现会偏向头,二分版必须也停在这里。
        (tricky.as_str(), 4.0, 1.0),
        (tricky.as_str(), 3.0, 1.0),
        (tricky.as_str(), 5.0, 1.5),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 0.9, 17.0),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 3.0, 17.0),
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 40.0, 17.0),
    ];
    for (text, max_width, size) in cases {
        assert_eq!(
            ellipsize(text, max_width, size, estimate()),
            ellipsize_linear(text, max_width, size, estimate()),
            "text={text:?} max={max_width} size={size}"
        );
    }
}

#[test]
fn ellipsize_binary_search_matches_the_linear_oracle() {
    let mut rng = Rng::new(0xe11);
    let weighted = [
        Weighted {
            per_char: 0.43,
            per_cluster: 0.61,
        },
        Weighted {
            per_char: 1.9,
            per_cluster: 0.05,
        },
    ];
    for case in 0..600 {
        let text = random_text(&mut rng, 24);
        let measure: &dyn Measure = if case % 3 == 0 {
            &weighted[case % weighted.len()]
        } else {
            estimate()
        };
        let widths = boundary_widths(&text, measure, &mut rng);
        for max_width in widths {
            for size in [1.0f32, 1.5] {
                let expected = ellipsize_linear(&text, max_width, size, measure);
                let got = ellipsize(&text, max_width, size, measure);
                assert_eq!(
                    got, expected,
                    "第 {case} 组:text={text:?} max={max_width} size={size}"
                );
            }
        }
    }
}

#[test]
fn ellipsize_stays_a_grapheme_aligned_prefix_and_suffix() {
    let mut rng = Rng::new(0xc1e);
    for _ in 0..300 {
        let text = random_text(&mut rng, 20);
        let max_width = rng.below(48) as f32 * 0.25;
        for size in [1.0f32, 1.5] {
            let out = ellipsize(&text, max_width, size, estimate());
            let context = format!("text={text:?} max={max_width} size={size} out={out:?}");
            if text.is_empty() {
                assert!(out.is_empty(), "空串没有可截的内容:{context}");
                continue;
            }
            if out.is_empty() {
                assert!(
                    Estimate.width("…", size) > max_width,
                    "只在该留空时留空:{context}"
                );
                continue;
            }
            assert!(
                Estimate.width(&out, size) <= max_width,
                "输出超预算:{context}"
            );
            if out == text {
                continue;
            }
            let (head, tail) = out.split_once('…').expect("截断结果含省略号");
            assert!(
                text.starts_with(head) && text.ends_with(tail),
                "头尾必须是原串的前缀/后缀:{context}"
            );
            // 头尾各自拼回去,必须正好是整簇拼起来的串,不能切半个簇。
            let clusters: Vec<&str> = text.graphemes(true).collect();
            let head_clusters = head.graphemes(true).count();
            let tail_clusters = tail.graphemes(true).count();
            assert_eq!(
                head,
                clusters[..head_clusters].concat(),
                "头是整簇前缀:{context}"
            );
            assert_eq!(
                tail,
                clusters[clusters.len() - tail_clusters..].concat(),
                "尾是整簇后缀:{context}"
            );
            assert!(
                head_clusters + tail_clusters < clusters.len(),
                "省略号至少要替掉一个簇:{context}"
            );
        }
    }
}

#[test]
fn ellipsize_uses_a_logarithmic_number_of_width_probes() {
    // 单个簇宽度固定,长度越长旧实现越慢;二分版的测宽次数只随 log 增长。
    for count in [8usize, 64, 512, 4096] {
        let text: String = (0..count)
            .map(|index| if index % 7 == 0 { "中" } else { "a" })
            .collect();
        let max_width = (count as f32) * 0.31;
        let binary = Counting::new(estimate());
        let out = ellipsize(&text, max_width, 1.0, &binary);
        let linear = Counting::new(estimate());
        let expected = ellipsize_linear(&text, max_width, 1.0, &linear);
        assert_eq!(out, expected, "count={count}");
        let budget = 6 * (count as f32).log2() as usize + 16;
        assert!(
            binary.calls() <= budget,
            "count={count}:二分版测宽 {} 次,超过 {budget}",
            binary.calls()
        );
        assert!(
            binary.calls() <= linear.calls(),
            "count={count}:二分 {} 次不该多于逐个试的 {} 次",
            binary.calls(),
            linear.calls()
        );
        if count >= 512 {
            assert!(
                binary.calls() * 4 < linear.calls(),
                "count={count}:二分 {} 次应明显少于逐个试的 {} 次",
                binary.calls(),
                linear.calls()
            );
        }
    }
}

/// 一份最小的面板输入;各测试只改自己关心的字段。
fn spec(items: &[&str], expand: bool, layout: Layout) -> PanelSpec {
    PanelSpec {
        width: 0.0,
        max_text_width: 0.0,
        expand,
        items: items
            .iter()
            .map(|text| Item {
                text: (*text).to_string(),
                hint: String::new(),
                selected: false,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout,
    }
}

#[test]
fn item_rects_and_grid_rects_cover_every_candidate_once() {
    for count in 0..=26usize {
        let texts: Vec<String> = (0..count).map(|index| format!("候选{index}")).collect();
        let borrowed: Vec<&str> = texts.iter().map(String::as_str).collect();
        for layout in [Layout::Wrap, Layout::Column] {
            let mut panel = spec(&borrowed, true, layout);
            if layout == Layout::Wrap {
                panel.grid = (0..count)
                    .map(|index| GridItem {
                        text: format!("页外{index}"),
                        index,
                        selected: false,
                    })
                    .collect();
            }
            let rows = item_rects(&panel, &Metrics::standard(), estimate());
            let extra = grid_rects(&panel, &Metrics::standard(), estimate());
            if layout == Layout::Column {
                assert_eq!(rows.len(), count, "竖排一行一条");
                assert!(extra.is_empty(), "竖排没有页外格");
            } else {
                assert_eq!(rows.len() + extra.len(), count * 2, "棋盘不重不漏");
            }
            let all: Vec<Rect> = rows.iter().chain(&extra).copied().collect();
            for pair in all.windows(2) {
                assert!(
                    !pair[0].contains(pair[1].center_x(), pair[1].center_y()),
                    "格子/行不能互相压住"
                );
            }
            for rect in &all {
                assert!(rect.width() >= 0.0 && rect.height() >= 0.0);
            }
        }
    }
}

#[test]
fn a_fractionally_scaled_strip_keeps_short_words_whole() {
    let metrics = Metrics::scaled(0.73);
    let spec = PanelSpec {
        width: STRIP_W * metrics.scale(),
        max_text_width: 0.0,
        expand: false,
        items: ["掠影", "略影", "掠映", "月影", "略映"]
            .into_iter()
            .map(|text| Item {
                text: text.into(),
                hint: String::new(),
                selected: false,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout: Layout::Wrap,
    };
    for (item, rect) in spec
        .items
        .iter()
        .zip(item_rects(&spec, &metrics, estimate()))
    {
        let budget = item_text_budget(&spec, item, rect, &metrics, estimate());
        assert_eq!(
            ellipsize(&item.text, budget, metrics.text, estimate()),
            item.text
        );
    }
}
