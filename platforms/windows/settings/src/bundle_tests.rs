use super::*;

/// 行尾归一:读取端用 `str::lines`,每行末尾的一个 `\r` 属于行尾。
fn normalize(text: &str) -> String {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 写出的每一块都必须在声明行数的下一行正好是配对的结束行。
fn assert_declared_counts(text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let Some(rest) = lines[index].strip_prefix(BEGIN) else {
            index += 1;
            continue;
        };
        let (name, count) = rest.rsplit_once(' ').expect("begin 行有行数");
        let count: usize = count.parse().expect("行数是数字");
        let footer = index + 1 + count;
        let expected = format!("{END}{name}");
        assert_eq!(
            lines.get(footer).copied(),
            Some(expected.as_str()),
            "第 {index} 行声明的 {count} 行与写出的内容不符"
        );
        index = footer + 1;
    }
}

fn round_trip(content: &str) {
    let blocks = vec![("block.txt".to_string(), content.to_string())];
    let text = pack(&blocks);
    assert_declared_counts(&text);
    let parsed = unpack(&text);
    assert_eq!(parsed.len(), 1, "内容 {content:?} 丢块:\n{text}");
    assert_eq!(parsed[0].0, "block.txt");
    assert_eq!(
        parsed[0].1,
        normalize(content),
        "内容 {content:?} 往返不一致"
    );
}

#[test]
fn pack_and_unpack_round_trip() {
    let blocks = vec![
        (
            "config.toml".to_string(),
            "scheme = \"full\"\npage_size = 5".to_string(),
        ),
        ("phrases.txt".to_string(), "你好,世界".to_string()),
        ("empty.txt".to_string(), String::new()),
    ];
    let text = pack(&blocks);
    assert!(is_bundle(&text), "{text}");
    assert_declared_counts(&text);
    let parsed = unpack(&text);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].0, "config.toml");
    assert_eq!(parsed[0].1, "scheme = \"full\"\npage_size = 5");
    assert_eq!(parsed[1].1, "你好,世界");
    assert_eq!(parsed[2].1, "");
}

/// 空块声明 0 行、不写内容行,结束行紧跟开头行。
#[test]
fn empty_block_declares_no_content_lines() {
    let text = pack(&[("empty.txt".to_string(), String::new())]);
    assert!(
        text.contains("### begin: empty.txt 0\n### end: empty.txt\n"),
        "{text}"
    );
}

/// 回归 #39:声明 2 行却只写 1 行,读取端会把结束行当内容。
#[test]
fn trailing_newlines_do_not_steal_the_footer() {
    for content in ["", "x", "x\n", "x\n\n", "\n\n\n", "\n", "x\ny\n\n"] {
        round_trip(content);
    }
    // 两个块接连打包:第一块的结束行绝不会变成第二块的开头。
    let text = pack(&[
        ("a".to_string(), "x\n\n".to_string()),
        ("b".to_string(), "y".to_string()),
    ]);
    assert_eq!(
        unpack(&text),
        vec![
            ("a".to_string(), "x\n\n".to_string()),
            ("b".to_string(), "y".to_string())
        ]
    );
}

#[test]
fn crlf_is_read_back_as_lf() {
    round_trip("a\r\nb\r\n");
    let parsed = unpack(&pack(&[("a".to_string(), "a\r\nb\r\n".to_string())]));
    assert_eq!(parsed[0].1, "a\nb\n");
    // 行内的孤立回车不是行尾,原样保留。
    round_trip("a\rb");
    round_trip("\r");
}

#[test]
fn pack_keeps_markers_inside_content() {
    let tricky = "### begin: fake 1\n### end: fake\n### lueying-backup v1";
    let text = pack(&[("punct.txt".to_string(), tricky.to_string())]);
    assert_declared_counts(&text);
    let parsed = unpack(&text);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1, tricky);
}

#[test]
fn arbitrary_block_names_round_trip() {
    let names = [
        "",
        "with space",
        "back\\slash",
        "line\nbreak",
        "carriage\rreturn",
        "### end: spoof",
        "🙂 unicode 名字",
        " leading and trailing ",
    ];
    for name in names {
        let text = pack(&[(name.to_string(), "content".to_string())]);
        assert_declared_counts(&text);
        assert_eq!(
            unpack(&text),
            vec![(name.to_string(), "content".to_string())],
            "名字 {name:?} 往返不一致"
        );
    }
}

#[test]
fn unpack_skips_broken_blocks() {
    let text = "### lueying-backup v1\n### begin: bad\n### begin: ok 1\n内容\n### end: ok\n";
    let parsed = unpack(text);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].0, "ok");
    assert_eq!(parsed[0].1, "内容");
}

/// 声明行数不对时整块丢弃,后面的好块仍然能读出来。
#[test]
fn corrupted_counts_skip_only_the_broken_block() {
    let good = pack(&[
        ("first".to_string(), "x\ny".to_string()),
        ("second".to_string(), "keep".to_string()),
    ]);
    for replacement in ["0", "1", "18446744073709551615", "not-a-number"] {
        let broken = good.replacen(
            "### begin: first 2",
            &format!("### begin: first {replacement}"),
            1,
        );
        let parsed = unpack(&broken);
        assert_eq!(
            parsed,
            vec![("second".to_string(), "keep".to_string())],
            "行数 {replacement} 时坏块没有跳过:\n{broken}"
        );
    }
    // 结束行名字不配对时也整块丢弃。
    let broken = good.replacen("### end: first", "### end: other", 1);
    assert_eq!(
        unpack(&broken),
        vec![("second".to_string(), "keep".to_string())]
    );
    // 不认识的块名转义同样按坏块跳过。
    let broken = good.replacen("### begin: first 2", "### begin: fir\\xst 2", 1);
    assert_eq!(
        unpack(&broken),
        vec![("second".to_string(), "keep".to_string())]
    );
}

/// 任意前缀都不能 panic;已经完整的块必须原样保留,且按原顺序出现。
#[test]
fn every_truncation_keeps_complete_blocks_or_drops_the_tail() {
    let blocks = vec![
        ("a".to_string(), "x\n\n".to_string()),
        ("b".to_string(), "### end: a".to_string()),
        ("c".to_string(), String::new()),
    ];
    let text = pack(&blocks);
    let expected: Vec<(String, String)> = blocks
        .iter()
        .map(|(name, content)| (name.clone(), normalize(content)))
        .collect();
    for end in text
        .char_indices()
        .map(|(index, _)| index)
        .chain([text.len()])
    {
        let parsed = unpack(&text[..end]);
        assert_eq!(parsed, expected[..parsed.len()], "前缀 {end} 解析错位");
    }
}

#[test]
fn is_bundle_requires_the_header_on_its_own_line() {
    assert!(is_bundle(&pack(&[])));
    assert!(is_bundle(&format!("{HEADER}\r\n")));
    assert!(!is_bundle(""));
    assert!(!is_bundle("### lueying-backup v10\n"));
    assert!(!is_bundle("x\n### lueying-backup v1\n"));
}

/// 小步确定性伪随机数;不引第三方依赖。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

const INTERESTING: &[char] = &[
    'a', 'Z', '0', ' ', '\n', '\r', '\\', '#', ':', '-', '\t', '你', '🙂', '\0',
];

fn random_text(rng: &mut Rng, max_len: usize) -> String {
    (0..rng.below(max_len + 1))
        .map(|_| {
            if rng.below(4) == 0 {
                char::from_u32(rng.next() as u32 % 0x11_0000).unwrap_or('x')
            } else {
                INTERESTING[rng.below(INTERESTING.len())]
            }
        })
        .collect()
}

/// 随机名字与内容(含空块、末尾换行、CRLF、伪造标记与转义字符)往返。
#[test]
fn randomized_blocks_round_trip() {
    let mut rng = Rng::new(0x5eed_1234_abcd_ef01);
    for _ in 0..800 {
        let count = 1 + rng.below(4);
        let blocks: Vec<(String, String)> = (0..count)
            .map(|_| (random_text(&mut rng, 12), random_text(&mut rng, 20)))
            .collect();
        let text = pack(&blocks);
        assert_declared_counts(&text);
        let expected: Vec<(String, String)> = blocks
            .iter()
            .map(|(name, content)| (name.clone(), normalize(content)))
            .collect();
        assert_eq!(unpack(&text), expected, "打包文本:\n{text}");
        // 任意位置改坏一个字节后仍能安全解析,不能 panic。
        if !text.is_empty() {
            let mut bytes = text.clone().into_bytes();
            let at = rng.below(bytes.len());
            bytes[at] ^= 1 << rng.below(8);
            let corrupted = String::from_utf8_lossy(&bytes);
            let _ = unpack(&corrupted);
        }
    }
}

/// 穷举短内容:覆盖空串、单个换行、行尾 CR、伪造标记与空格。
#[test]
fn exhaustive_short_contents_round_trip() {
    const ALPHABET: &[char] = &['a', '\n', '\r', '#', ' '];
    let mut contents = vec![String::new()];
    for length in 1..=4 {
        let mut level = vec![String::new()];
        for _ in 0..length {
            level = level
                .into_iter()
                .flat_map(|prefix| {
                    ALPHABET.iter().map(move |ch| {
                        let mut next = prefix.clone();
                        next.push(*ch);
                        next
                    })
                })
                .collect();
        }
        contents.extend(level);
    }
    for content in contents {
        round_trip(&content);
    }
}
