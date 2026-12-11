//! 更新清单的回归:字段校验、内置公钥验签与已知答案向量。
//!
//! 向量由仓库外的发布种子(node WebCrypto 同款 Ed25519)签出;清单字节
//! 一字不差地嵌在这里,防止常量与签名错位。

use super::{MANIFEST_NAME, MAX_MANIFEST_BYTES, parse, verify};

const SAMPLE: &str = r#"{
  "version": 1,
  "release": "0.2.0",
  "notes": "示例清单",
  "files": [
    {
      "name": "lueying-0.2.0-setup.exe",
      "size": 12345678,
      "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
      "mirrors": [
        "https://github.com/ukjent7/lueying/releases/download/v0.2.0/lueying-0.2.0-setup.exe",
        "https://mirror.example.com/lueying/lueying-0.2.0-setup.exe"
      ]
    }
  ]
}
"#;

/// 已知答案:发布种子对 `SAMPLE` 字节原文的 Ed25519 签名。
const SAMPLE_SIG: &str = "6d3907111ec06cbed18efd855a6927b13096ac1d19281a9719bd94be17b449b9\
2ffa44939b0b43eb817cf7797bcfc2357da81372131a9e64411d81ea9b819808";

#[test]
fn verifies_known_answer_vector() {
    assert_eq!(SAMPLE.len(), 438, "向量字节必须与签名时一致");
    let manifest = verify(SAMPLE.as_bytes(), SAMPLE_SIG).expect("内置公钥必须验过发布种子的签名");
    assert_eq!(manifest.release, "0.2.0");
    assert_eq!(manifest.version, 1);
    let installer = manifest.installer("0.2.0").expect("安装包条目");
    assert_eq!(installer.sha256.len(), 64);
    assert_eq!(
        installer.mirror().expect("镜像"),
        "https://github.com/ukjent7/lueying/releases/download/v0.2.0/lueying-0.2.0-setup.exe"
    );
    assert!(
        installer.matches("LUEYING-0.2.0-SETUP.EXE"),
        "匹配忽略大小写"
    );
}

#[test]
fn rejects_tampered_manifest() {
    let tampered = SAMPLE.replace("0.2.0", "0.2.1");
    assert_ne!(tampered, SAMPLE);
    let error = verify(tampered.as_bytes(), SAMPLE_SIG).expect_err("改过字节的清单必须验不过");
    assert!(error.contains("签名验证失败"), "{error}");
}

#[test]
fn rejects_bad_signature_text() {
    let short = verify(SAMPLE.as_bytes(), "abcd");
    assert!(short.is_err(), "长度不对的签名要被拒绝");
    let junk = "g".repeat(128);
    let error = verify(SAMPLE.as_bytes(), &junk).expect_err("非十六进制要被拒绝");
    assert!(error.contains("十六进制"), "{error}");
    let zeros = "0".repeat(128);
    let error = verify(SAMPLE.as_bytes(), &zeros).expect_err("全零签名必须验不过");
    assert!(error.contains("签名验证失败"), "{error}");
}

#[test]
fn parses_rejects_bad_fields() {
    let parse = |text: &str| parse(text.as_bytes());
    assert!(
        parse(r#"{"version":2,"release":"0.2.0","files":[]}"#).is_err(),
        "版本要校验"
    );
    assert!(
        parse(r#"{"version":1,"release":"","files":[]}"#)
            .err()
            .is_some_and(|error| error.contains("release")),
        "空 release 要报原因"
    );
    assert!(
        parse(r#"{"version":1,"release":"0.2.0","files":[]}"#)
            .err()
            .is_some_and(|error| error.contains("没有文件")),
        "空 files 要报原因"
    );
    let dup = r#"{"version":1,"release":"0.2.0","files":[
        {"name":"a.exe","size":1,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","mirrors":["https://a/x"]},
        {"name":"A.EXE","size":1,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","mirrors":["https://a/x"]}]}"#;
    let error = parse(dup).expect_err("重名要被拒绝");
    assert!(error.contains("重复声明"), "{error}");
    let path = r#"{"version":1,"release":"0.2.0","files":[
        {"name":"../a.exe","size":1,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","mirrors":["https://a/x"]}]}"#;
    assert!(parse(path).is_err(), "路径分隔与越界名要被拒绝");
    let http = r#"{"version":1,"release":"0.2.0","files":[
        {"name":"a.exe","size":1,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","mirrors":["http://a/x"]}]}"#;
    let error = parse(http).expect_err("非 https 镜像要被拒绝");
    assert!(error.contains("https"), "{error}");
    let sha = r#"{"version":1,"release":"0.2.0","files":[
        {"name":"a.exe","size":1,"sha256":"abc","mirrors":["https://a/x"]}]}"#;
    let error = parse(sha).expect_err("短哈希要被拒绝");
    assert!(error.contains("十六进制"), "{error}");
    let no_mirror = r#"{"version":1,"release":"0.2.0","files":[
        {"name":"a.exe","size":1,"sha256":"0000000000000000000000000000000000000000000000000000000000000000","mirrors":[]}]}"#;
    let error = parse(no_mirror).expect_err("空镜像要被拒绝");
    assert!(error.contains("镜像"), "{error}");
}

#[test]
fn installer_reports_missing_entry() {
    let manifest = parse(SAMPLE.as_bytes()).expect("样例可解析");
    let error = manifest
        .installer("9.9.9")
        .expect_err("版本对不上要报可读原因");
    assert!(error.contains("lueying-9.9.9-setup.exe"), "{error}");
}

#[test]
fn parse_rejects_oversize() {
    let big = vec![b'{'; MAX_MANIFEST_BYTES + 1];
    let error = parse(&big).expect_err("超大清单要被拒绝");
    assert!(error.contains("超过"), "{error}");
}

#[test]
fn manifest_name_matches_release_asset() {
    assert_eq!(MANIFEST_NAME, "lueying-manifest.json");
}

/// 与 `xtask::manifest::MAX_MIRRORS` 同一个数;生成器与客户端要一起改。
const MAX_MIRRORS: usize = 8;

fn manifest_with_mirrors(mirrors: &[String]) -> Vec<u8> {
    serde_json::json!({
        "version": 1,
        "release": "0.2.0",
        "files": [{
            "name": "lueying-0.2.0-setup.exe",
            "size": 12345,
            "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "mirrors": mirrors,
        }],
    })
    .to_string()
    .into_bytes()
}

fn https_mirrors(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("https://mirror-{index}.example.com/lueying-setup.exe"))
        .collect()
}

/// 穷举 0..=12:1..=8 条 https 镜像接受,0 与 >8 拒绝,边界与 xtask 一致。
#[test]
fn mirror_count_boundary_matches_xtask() {
    for count in 0..=12 {
        let mirrors = https_mirrors(count);
        let parsed = parse(&manifest_with_mirrors(&mirrors));
        if (1..=MAX_MIRRORS).contains(&count) {
            let manifest = parsed.unwrap_or_else(|error| panic!("{count} 条镜像应接受: {error}"));
            assert_eq!(manifest.files[0].mirrors, mirrors);
            assert_eq!(manifest.files[0].mirror().unwrap(), mirrors[0]);
        } else {
            let error = parsed.expect_err("越界镜像数量必须被拒绝");
            if count == 0 {
                assert!(error.contains("没有镜像"), "{error}");
            } else {
                assert!(error.contains("最多 8 条"), "{error}");
                assert!(error.contains(&count.to_string()), "{error}");
            }
        }
    }
}

/// 1..=8 条里混进一条非 https 就整份拒绝;数量合法不代表地址合法。
#[test]
fn every_https_entry_is_checked() {
    for count in 1..=MAX_MIRRORS {
        for bad in 0..count {
            let mut mirrors = https_mirrors(count);
            mirrors[bad] = format!("http://mirror-{bad}.example.com/lueying-setup.exe");
            let error =
                parse(&manifest_with_mirrors(&mirrors)).expect_err("非 https 镜像必须整份拒绝");
            assert!(error.contains("https"), "{error}");
        }
    }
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

/// 随机镜像条数与随机 https 路径:接受与否只由 1..=8 决定。
#[test]
fn randomized_mirror_lists_follow_the_boundary() {
    let mut rng = Rng::new(0xfeed_face_cafe_0001);
    for _ in 0..400 {
        let count = rng.below(13);
        let mirrors: Vec<String> = (0..count)
            .map(|index| {
                let token: String = (0..rng.below(10) + 1)
                    .map(|_| char::from(b'a' + rng.below(26) as u8))
                    .collect();
                format!("https://cdn.example.com/{index}/{token}/setup.exe")
            })
            .collect();
        let parsed = parse(&manifest_with_mirrors(&mirrors));
        assert_eq!(
            parsed.is_ok(),
            (1..=MAX_MIRRORS).contains(&count),
            "{count} 条镜像的接受结果不对"
        );
        if let Ok(manifest) = parsed {
            assert_eq!(manifest.files[0].mirrors, mirrors);
        }
    }
}
