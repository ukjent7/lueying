use super::*;

fn sample() -> Files {
    // 文本块按规范补尾换行;样例自带尾换行才能逐字节 roundtrip。
    let mut manifest =
        r#"{"id":"demo","name":"演示","version":"0.1.0","api": 4,"wasm":"demo.wasm"}"#
            .as_bytes()
            .to_vec();
    manifest.push(b'\n');
    vec![
        ("manifest.json".into(), manifest),
        ("demo.wasm".into(), vec![0, 1, 2, 3, 250, 251]),
        (
            "docs/说明.md".into(),
            "# 标题\n\n正文\n".as_bytes().to_vec(),
        ),
    ]
}

#[test]
fn round_trips_files() {
    let packed = encode(&sample()).unwrap();
    // 二进制块原样内嵌,整包不保证 UTF-8;只看可读的控制行。
    let text = String::from_utf8_lossy(&packed);
    assert!(text.starts_with("### lueying-pack v2\n"));
    assert!(text.contains("### begin: manifest.json 1\n"));
    assert!(text.contains("### binary: demo.wasm 6\n"));
    assert_eq!(decode(&packed).unwrap(), sample());
}

#[test]
fn keeps_blank_lines_and_empty_files() {
    let files: Files = vec![
        ("empty.txt".into(), Vec::new()),
        ("gaps.txt".into(), "第一行\n\n第三行\n".as_bytes().to_vec()),
    ];
    assert_eq!(decode(&encode(&files).unwrap()).unwrap(), files);
}

#[test]
fn rejects_bad_header_and_truncation() {
    let packed = encode(&sample()).unwrap();
    assert!(decode(b"### lueying-pack v1\n").is_err());
    assert!(decode(b"").is_err());
    for cut in [0usize, 5, 15, 20, packed.len() - 1] {
        assert!(decode(&packed[..cut]).is_err(), "截断到 {cut}");
    }
    // 未知控制行:整体拒绝,宁可失败也不静默丢文件。
    let mut junk = packed.clone();
    junk.truncate(packed.len() - 1);
    junk.extend_from_slice(b"\n### stray\n");
    assert!(decode(&junk).is_err());
}

#[test]
fn rejects_unsafe_and_duplicate_names() {
    for name in [
        "",
        "consent.json",
        "/abs.txt",
        "a\\b.txt",
        "../escape.txt",
        "dir/.hidden.txt",
        "dir//x.txt",
    ] {
        let files: Files = vec![(name.to_string(), b"x".to_vec())];
        assert!(encode(&files).is_err(), "{name}");
        let mut packed = format!("{PACK_HEADER}\n").into_bytes();
        packed.extend_from_slice(format!("### binary: {name} 1\n").as_bytes());
        packed.extend_from_slice(b"x\n");
        assert!(decode(&packed).is_err(), "{name}");
    }
    let dup: Files = vec![
        ("a.txt".into(), b"1".to_vec()),
        ("a.txt".into(), b"2".to_vec()),
    ];
    assert!(encode(&dup).is_err());
    // 手工构造同名块,decode 侧同样拒绝。
    let mut packed = format!("{PACK_HEADER}\n").into_bytes();
    for body in ["1", "2"] {
        packed.extend_from_slice(b"### begin: a.txt 1\n");
        packed.extend_from_slice(body.as_bytes());
        packed.push(b'\n');
        packed.extend_from_slice(b"### end: a.txt\n");
    }
    assert!(decode(&packed).is_err());
}

#[test]
fn rejects_non_utf8_text_and_broken_binary_block() {
    let files: Files = vec![("note.txt".into(), vec![0xff, 0xfe])];
    assert!(encode(&files).is_err());
    // 字节块缺尾换行。
    let mut packed = format!("{PACK_HEADER}\n").into_bytes();
    packed.extend_from_slice(b"### binary: demo.wasm 2\n");
    packed.extend_from_slice(b"ab");
    assert!(decode(&packed).is_err());
    // end 行对不上。
    let mut packed = format!("{PACK_HEADER}\n").into_bytes();
    packed.extend_from_slice(b"### begin: a.txt 1\n");
    packed.extend_from_slice(b"x\n### end: b.txt\n");
    assert!(decode(&packed).is_err());
}

/// 历史 bug `8e64d8b6` 的属性网:0 文件容器必须拒绝;任意非空文件集
/// (含空文件、二进制任意字节、空行与多级目录)编码再解码逐字节相同。
mod roundtrip_properties {
    use crate::test_support::Rng;

    use super::*;

    const TEXT_EXTS: [&str; 4] = ["json", "txt", "md", "toml"];
    const STEMS: [&str; 6] = ["note", "data", "说明", "file-1", "x", "素材"];
    const DIRS: [&str; 5] = ["a", "b", "docs", "素材", "sub"];

    fn text(rng: &mut Rng) -> String {
        let lines = rng.below(5);
        let mut out = String::new();
        for _ in 0..lines {
            let len = rng.below(12);
            for _ in 0..len {
                let token = *rng.pick(&["a", "Z", "0", " ", "中", "文", "-", "。"]);
                out.push_str(token);
            }
            out.push('\n');
        }
        out
    }

    fn name(rng: &mut Rng, used: &mut Vec<String>, binary: bool) -> String {
        loop {
            let mut parts: Vec<String> = Vec::new();
            for _ in 0..rng.below(3) {
                parts.push((*rng.pick(&DIRS)).to_string());
            }
            let stem = *rng.pick(&STEMS);
            let ext = if binary {
                *rng.pick(BINARY_EXTS)
            } else {
                *rng.pick(&TEXT_EXTS)
            };
            parts.push(format!("{stem}-{}.{ext}", rng.below(1000)));
            let name = parts.join("/");
            if !used.contains(&name) {
                used.push(name.clone());
                return name;
            }
        }
    }

    fn container(rng: &mut Rng) -> Files {
        let count = 1 + rng.below(8);
        let mut used = Vec::new();
        let mut files = Files::new();
        for _ in 0..count {
            let binary = rng.bool();
            let name = name(rng, &mut used, binary);
            let bytes = if binary {
                rng.bytes(300)
            } else {
                text(rng).into_bytes()
            };
            files.push((name, bytes));
        }
        files
    }

    #[test]
    fn arbitrary_nonempty_containers_round_trip_identically() {
        for seed in 0..256 {
            let mut rng = Rng::new(seed);
            let files = container(&mut rng);
            let packed = encode(&files).unwrap_or_else(|error| panic!("seed {seed}: {error}"));
            assert_eq!(
                decode(&packed).unwrap_or_else(|error| panic!("seed {seed}: {error}")),
                files,
                "seed {seed}"
            );
        }
    }

    #[test]
    fn zero_entry_containers_are_rejected() {
        assert!(encode(&Files::new()).is_err());
        assert!(decode(format!("{PACK_HEADER}\n").as_bytes()).is_err());
        assert!(decode(format!("{PACK_HEADER}\n\n").as_bytes()).is_err());
    }

    #[test]
    fn arbitrary_and_truncated_bytes_never_panic() {
        for seed in 0..256 {
            let mut rng = Rng::new(seed ^ 0x8e64_d8b6);
            let mut data = PACK_HEADER.as_bytes().to_vec();
            data.push(b'\n');
            data.extend_from_slice(&rng.bytes(80));
            let _ = decode(&data);
            let _ = decode(&rng.bytes(80));
        }
        let packed = encode(&sample()).expect("样例包");
        // 截在块边界上可以是一个合法的前缀包,只要求不 panic;
        // 截掉最后一个换行则一定破坏最后一个块。
        for cut in 0..packed.len() {
            let _ = decode(&packed[..cut]);
        }
        assert!(decode(&packed[..packed.len() - 1]).is_err());
    }

    #[test]
    fn duplicate_names_are_rejected() {
        for seed in 0..32 {
            let mut rng = Rng::new(seed);
            let mut files = container(&mut rng);
            let (name, bytes) = files[rng.below(files.len())].clone();
            files.push((name, bytes));
            assert!(encode(&files).is_err());
        }
    }
}
