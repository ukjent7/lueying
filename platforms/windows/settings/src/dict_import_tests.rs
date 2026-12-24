use super::*;

fn lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

#[test]
fn decodes_utf8_with_and_without_bom() {
    assert_eq!(decode("你好\tnihao\n".as_bytes()), "你好\tnihao\n");
    let mut with_bom = vec![0xEF, 0xBB, 0xBF];
    with_bom.extend_from_slice("你好".as_bytes());
    assert_eq!(decode(&with_bom), "你好");
}

#[test]
fn decodes_utf16_with_bom() {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in "你好".encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    assert_eq!(decode(&bytes), "你好");
}

#[test]
fn decodes_gb18030_when_not_utf8() {
    let (encoded, _, _) = encoding_rs::GB18030.encode("词库");
    assert_eq!(decode(&encoded), "词库");
}

#[test]
fn parses_standard_tsv_dictionary() {
    let text = "你好\tni hao\t1000\n中国\tshi'zhong\t20000\n";
    let report = parse(text);
    assert_eq!(report.imported, 2);
    assert_eq!(report.skipped, 0);
    let rows = lines(&report.text);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].starts_with("w\tni'hao\t你好\t"), "{rows:?}");
    assert!(rows[1].starts_with("w\tshi'zhong\t中国\t"), "{rows:?}");
}

#[test]
fn parses_continuous_pinyin_without_separator() {
    let report = parse("你好\tnihao\t1000\n");
    assert_eq!(report.imported, 1);
    assert!(
        report.text.starts_with("w\tni'hao\t你好\t"),
        "{}",
        report.text
    );
}

#[test]
fn weight_becomes_log_scaled_uses() {
    // 权重 1000 → 使用次数 10,导入的词压过普通候选又不至于清场。
    let report = parse("你好\tni hao\t1000\n");
    let row = report.text.lines().next().unwrap();
    let cols: Vec<&str> = row.split('\t').collect();
    let uses: u32 = cols[3].parse().unwrap();
    assert_eq!(uses, 10);
}

#[test]
fn keeps_engine_record_lines_untouched() {
    // 导出文件里的记录行要原样回去,不然模糊组、置顶与词记忆就丢了。
    let text = "w\tni'hao\t你好\t3\t1.5\t1700000000\t0\np\tni'hao\t你好\ng\tzcs\t5\t1700000000\n";
    let report = parse(text);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.text, text);
}

/// 本机导出的九类记录必须零丢失地往返。
///
/// 回归:`x` / `f` / `r` / `e` 以前不在识别列表里,会被当成第三方词表
/// 解析失败后整行丢掉 —— 这是真实的迁移丢数据 bug。
#[test]
fn keeps_all_nine_engine_record_kinds_untouched() {
    let text = concat!(
        "w\tni'hao\t你好\t3\t1.5\t1700000000\t0\n",
        "x\tni'hao\t你好\t2\t1700000100\n",
        "f\tni'hao\t你好\t3\t1700000000\t上午\n",
        "r\tnihao\t你好\t2\t1\t1700000200\t*上午\n",
        "t\t你好\t世界\t2\t1\t1700000300\n",
        "g\tzcs\t5\t1700000000\t*上午\n",
        "a\trq\t!date\t2\t1700000400\n",
        "p\tni\t你\n",
        "e\tgithub\tGitHub\t2\t1\t1700000500\n",
    );
    let report = parse(text);
    assert_eq!(report.skipped, 0, "九类记录不能有跳过");
    assert_eq!(report.imported, 0, "记录行已带学习数据,不再折算");
    assert_eq!(report.text, text);
    assert!(!report.needs_dict());
}

/// 旧版只导五类(`w` `t` `g` `a` `p`)的档案仍能原样回去。
///
/// 老 `g` 没有左邻列、老 `r` 没有左邻列;`g` 的 4 列与 `r` 的 6 列
/// 都必须继续被认成完整记录。
#[test]
fn old_five_kind_exports_still_round_trip() {
    let text = concat!(
        "w\tni'hao\t你好\t3\t1.5\t1700000000\t0\n",
        "t\t你好\t世界\t2\t1\t1700000300\n",
        "g\tzcs\t5\t1700000000\n",
        "a\trq\t!date\t2\t1700000400\n",
        "p\tni\t你\n",
    );
    let report = parse(text);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.imported, 0);
    assert_eq!(report.text, text);

    // 老 `r` 不带左邻串(6 列)同样不能丢。
    let old_raw = "r\tnihao\t你好\t2\t1\t1700000200\n";
    let report = parse(old_raw);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.text, old_raw);
}

/// 第三方词表与本机记录混排:两边都不能丢也不能互相吃掉。
#[test]
fn mixed_third_party_and_engine_records_both_survive() {
    let text = concat!(
        "你好\tni hao\t1000\n",
        "x\tni'hao\t你好\t2\t1700000100\n",
        "重庆\n",
        "g\tzcs\t5\t1700000000\n",
        "词库\tci ku\t500\n",
        "e\tgithub\tGitHub\t2\t1\t1700000500\n",
    );
    let mut report = parse(text);
    assert_eq!(report.skipped, 0);
    assert_eq!(report.imported, 2);
    assert!(report.needs_dict(), "重庆 等主词典补读音");
    // 本机记录逐字保留。
    assert!(report.text.contains("x\tni'hao\t你好\t2\t1700000100\n"));
    assert!(report.text.contains("g\tzcs\t5\t1700000000\n"));
    assert!(
        report
            .text
            .contains("e\tgithub\tGitHub\t2\t1\t1700000500\n")
    );
    // 第三方词表折算成本机词记忆。
    assert!(report.text.contains("w\tni'hao\t你好\t"));
    assert!(report.text.contains("w\tci'ku\t词库\t"));

    report.resolve_from(&|w| (w == "重庆").then(|| "chong'qing".to_string()));
    assert!(report.text.contains("w\tchong'qing\t重庆\t"));
    assert_eq!(report.imported, 3);
}

/// 列数不对的“记录行”不能被当成本机记录直通。
#[test]
fn short_rows_with_record_prefix_are_not_engine_lines() {
    // 3 列只可能是标准词表(词 / 拼音 / 权重),不是 `w` 或 `e` 记录。
    let report = parse("w\tni hao\t1000\n");
    assert_eq!(report.imported, 1);
    assert!(report.text.starts_with("w\tni'hao\tw\t"), "{}", report.text);
    let report = parse("e\tni hao\t1000\n");
    assert_eq!(report.imported, 1);
    assert!(report.text.starts_with("w\tni'hao\te\t"), "{}", report.text);
}

#[test]
fn standard_row_with_extra_column_is_not_native() {
    let report = parse("你好\tni hao\t1000\t2020\n");
    assert_eq!(report.imported, 1);
    assert!(
        report.text.starts_with("w\tni'hao\t你好\t"),
        "{}",
        report.text
    );
}

#[test]
fn skips_rows_whose_syllable_count_misses() {
    let report = parse("你好\tni\t1000\n");
    assert_eq!(report.imported, 0);
    assert_eq!(report.skipped, 1);
}

#[test]
fn reads_hanzi_only_list_from_main_dictionary() {
    let table = std::collections::HashMap::from([("重庆", "chong'qing"), ("北京", "bei'jing")]);
    let mut report = parse("重庆\n不认识\n");
    assert!(report.needs_dict());
    report.resolve_from(&|w| table.get(w).map(|k| k.to_string()));
    assert_eq!(report.imported, 1);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.no_pinyin, 1);
    assert!(
        report.text.starts_with("w\tchong'qing\t重庆\t"),
        "{}",
        report.text
    );
}

#[test]
fn reads_hanzi_only_list_from_reading_table() {
    let table =
        std::collections::HashMap::from([("重庆", "chong'qing"), ("重庆市", "chong'qing'shi")]);
    let mut report = parse("重庆\n重庆市\n不认识\n");
    report.resolve_from(&|w| table.get(w).map(|k| k.to_string()));
    assert_eq!(report.imported, 2);
    assert_eq!(report.no_pinyin, 1);
    assert!(report.text.contains("w\tchong'qing\t重庆\t"));
    assert!(report.text.contains("w\tchong'qing'shi\t重庆市\t"));
}

fn temp_v1_root(tag: &str) -> std::path::PathBuf {
    let thread: String = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let dir = std::env::temp_dir().join(format!(
        "lueying-settings-v1-{tag}-{}-{thread}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn base_lyb_candidates_prefer_newest_canonical_generation() {
    let root = temp_v1_root("candidates");
    for name in ["2", "10"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("base.lyb"), b"x").unwrap();
    }
    // 非规范十进制目录(前导零、零、非数字)不算代际。
    for name in ["007", "0", "beta"] {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("base.lyb"), b"x").unwrap();
    }
    assert_eq!(
        base_lyb_candidates(&root),
        vec![
            root.join("10").join("base.lyb"),
            root.join("2").join("base.lyb")
        ]
    );
    std::fs::write(root.join("base.lyb"), b"x").unwrap();
    let with_fallback = base_lyb_candidates(&root);
    assert_eq!(with_fallback.len(), 3);
    assert_eq!(with_fallback[2], root.join("base.lyb"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn base_lyb_candidates_fall_back_to_root_generation_dir() {
    let root = temp_v1_root("rootonly");
    assert!(base_lyb_candidates(&root).is_empty());
    std::fs::write(root.join("base.lyb"), b"x").unwrap();
    assert_eq!(base_lyb_candidates(&root), vec![root.join("base.lyb")]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hanzi_only_list_without_dictionary_is_skipped() {
    let mut report = parse("重庆\n");
    report.resolve(None);
    assert_eq!(report.imported, 0);
    assert_eq!(report.skipped, 1);
    assert_eq!(report.no_pinyin, 1);
}

#[test]
fn normalizes_pinyin_aliases() {
    assert_eq!(key_of("lue").as_deref(), Some("lve"));
    assert_eq!(key_of("nue").as_deref(), Some("nve"));
    assert_eq!(key_of("ni3 hao3").as_deref(), Some("ni'hao"));
    assert_eq!(key_of("ni hao").as_deref(), Some("ni'hao"));
    assert_eq!(key_of("nihao").as_deref(), Some("ni'hao"));
    assert_eq!(key_of("中文").as_deref(), None);
    assert_eq!(key_of("").as_deref(), None);
}

#[test]
fn splits_into_line_aligned_chunks() {
    let text = "a\tb\t1\t2\n".repeat(10);
    let chunks = split(&text, 30);
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|chunk| chunk.ends_with('\n')));
    let joined: String = chunks.concat();
    assert_eq!(joined, text);
}

#[test]
fn comments_and_blank_lines_are_ignored() {
    let report = parse("# 词表头\n\n你好\tni hao\t1000\n");
    assert_eq!(report.imported, 1);
    assert_eq!(report.skipped, 0);
}
