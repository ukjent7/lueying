//! 损坏 PYD4 的模糊测试：任意字节都不能让读路径 panic。
//!
//! 两条入口都测：
//! * `try_from_bytes` 是完整校验，损坏文件应返回 `Err`；
//! * `from_bytes` 是 mmap 快速入口，只做段算术检查，仍可能接受「结构合法但
//!   记录内容坏了」的文件，所以后续查询必须靠带边界检查的访问器保证不 panic。
//!
//! 单测覆盖不到写入口的截断/篡改，这里用确定性 PRNG 反复打。

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use lueying_dict::{Backing, Dictionary3, Unit};

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn base_dictionary() -> Vec<u8> {
    Dictionary3::pack(&[
        ("你".to_string(), 900, "ni".to_string()),
        ("好".to_string(), 800, "hao".to_string()),
        ("你好".to_string(), 700, "ni'hao".to_string()),
        ("还回".to_string(), 500, "hai'hui".to_string()),
        ("还回".to_string(), 500, "huan'hui".to_string()),
        ("长".to_string(), 400, "chang".to_string()),
        ("行".to_string(), 300, "xing".to_string()),
        ("长安行".to_string(), 200, "chang'an'xing".to_string()),
        ("长安行".to_string(), 900, "chang'an'hang".to_string()),
        ("阿嬷".to_string(), 150, "a'ma".to_string()),
        ("略".to_string(), 100, "lve".to_string()),
        ("虐".to_string(), 90, "nve".to_string()),
        ("𬺓𬺓".to_string(), 80, "chu'chu".to_string()),
    ])
}

fn exercise(dict: &Dictionary3) {
    let queries: [&[Unit<'_>]; 6] = [
        &[Unit::full("ni"), Unit::full("hao")],
        &[Unit::abbrev("n"), Unit::abbrev("h")],
        &[Unit::full("huan"), Unit::full("hui")],
        &[Unit::abbrev("h"), Unit::full("hui")],
        &[Unit::full("chang"), Unit::full("an"), Unit::full("hang")],
        &[Unit::full("zzz")],
    ];
    for units in queries {
        let _ = dict.lookup(units);
        let _ = dict.has_extension(units);
    }
    for prefix in ["ni", "ni'hao", "h", "lve", "nve", ""] {
        for max in [0, 1, 3, 64] {
            let _ = dict.lookup_prefix(prefix, max);
        }
        let _ = dict.has_key_prefix(prefix);
    }
    let _ = dict.lookup_sig("nh", 8);
    let _ = dict.has_sig_prefix("nh");
    let _ = dict.iter().take(128).count();
    let _ = dict.total_weight();
    let words: HashSet<&str> = dict.iter().take(32).map(|word| word.word).collect();
    let _ = dict.reading_keys_for(&words);
    let _ = dict.to_vec();
    let _ = dict.is_empty();
}

fn check(label: impl std::fmt::Display, bytes: Vec<u8>) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(dict) = Dictionary3::try_from_bytes(Backing::Owned(bytes.clone())) {
            exercise(&dict);
        }
        if let Some(dict) = Dictionary3::from_bytes(Backing::Owned(bytes)) {
            exercise(&dict);
        }
    }));
    assert!(outcome.is_ok(), "{label}: 损坏字节让读路径 panic 了");
}

#[test]
fn every_truncated_prefix_is_rejected_without_panicking() {
    let bytes = base_dictionary();
    for len in 0..bytes.len() {
        let prefix = bytes[..len].to_vec();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            Dictionary3::try_from_bytes(Backing::Owned(prefix))
        }));
        let result = outcome.expect("截断前缀让 try_from_bytes panic 了");
        assert!(result.is_err(), "截断到 {len} 字节仍被当成合法 PYD4");
    }
}

#[test]
fn mutated_bytes_never_panic() {
    let base = base_dictionary();
    for seed in 1..=600u64 {
        let mut rng = Rng::new(seed);
        let mut bytes = base.clone();
        let flips = 1 + rng.below(8);
        for _ in 0..flips {
            let at = rng.below(bytes.len());
            bytes[at] = match rng.below(3) {
                0 => 0,
                1 => 0xFF,
                _ => bytes[at] ^ (1u8 << rng.below(8)),
            };
        }
        if rng.below(4) == 0 {
            let at = rng.below(bytes.len());
            let len = rng.below(32);
            let end = (at + len).min(bytes.len());
            bytes[at..end].fill(0xA5);
        }
        check(seed, bytes);
    }
}

#[test]
fn random_and_truncated_blobs_never_panic() {
    for seed in 1..=400u64 {
        let mut rng = Rng::new(seed ^ 0x9E37_79B9_7F4A_7C15);
        let mut bytes = vec![0u8; rng.below(512)];
        for byte in &mut bytes {
            *byte = rng.next() as u8;
        }
        if rng.below(2) == 0 && bytes.len() >= 8 {
            bytes[..8].copy_from_slice(b"PYD4\x00\x00\x00\x01");
        }
        check(seed, bytes);

        let base = base_dictionary();
        let cut = rng.below(base.len() + 1);
        let mut prefix = base[..cut].to_vec();
        if !prefix.is_empty() {
            let at = rng.below(prefix.len());
            prefix[at] ^= 0x5A;
        }
        check(seed, prefix);
    }
}

#[test]
fn valid_bytes_pass_checked_loading() {
    let bytes = base_dictionary();
    let checked = Dictionary3::try_from_bytes(Backing::Owned(bytes.clone()))
        .expect("pack 的结果必须能通过完整校验");
    let fast = Dictionary3::from_bytes(Backing::Owned(bytes)).expect("pack 的结果必须能读回");
    assert_eq!(checked.len(), fast.len());
    assert_eq!(checked.total_weight(), fast.total_weight());
}
