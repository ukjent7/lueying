//! 单字读音表:每个字能怎么读。
//!
//! 读音键不再进词典,查询时由这张表把「用户打的音节」展开成「可能是哪些字」。
//! 每个字存两份读音,用途不同:
//!
//! * **全部读音**:查询的合法判据。宁全勿缺——少一条读音,那一类打法的词就永远
//!   打不出来。并集来自 pinyin-data(mozillazg,MIT)。
//! * **规范读音**:建桶与注音用。《通用规范汉字表》8105 字给出的规范读音,
//!   第一个是最常用的那个。建桶只按规范读音,桶才不会因为冷僻异读膨胀。
//!
//! 数据源是 [`data/readings.tsv`](../../../data/readings.tsv),`build.rs` 在构建期
//! 校验 8105 条并生成静态表。运行时仍是排序后的 `&'static [&'static str]`,
//! 查询走二分;静态引用不占堆内存,驻留内存与词典档位无关,这一点在 Windows
//! 内存门禁里是硬约束。
//!
//! `include!` 生成物里只有唯一音节表和 `TABLE`。每条记录引用唯一音节表里的项,
//! 同一个读音在所有字之间共享一份 `&str`，不重复写字面量。

// @generated 起点由 build.rs 写入 OUT_DIR;这里只做引用。
include!(concat!(env!("OUT_DIR"), "/readings_gen.rs"));
/// 这个字的全部读音(查询判据)。表外字返回空切片。
pub fn readings(ch: char) -> &'static [&'static str] {
    index(ch).map_or(&[], |at| TABLE[at].1)
}

/// 这个字的规范读音(建桶与注音用)。第一个是它最常用的读音。
pub fn primary(ch: char) -> &'static [&'static str] {
    index(ch).map_or(&[], |at| TABLE[at].2)
}

/// 基本平面内表覆盖的码点区间。区间外只有非 BMP 字,走二分。
const DIRECT_MIN: u32 = 0x3447;
const DIRECT_MAX: u32 = 0x9fcf;
/// 码点直接下标:`DIRECT[c - DIRECT_MIN]` 是 `TABLE` 里的位置,`u16::MAX` 表示表外字。
///
/// 逐字判据每键要查上万次单字读音,二分每次约 13 步随机访存。表覆盖的码点
/// 是连续的稠密区间(8105 字 / 27529 槽),一张 55 KiB 的只读下标表就能免掉二分,
/// 静态段增长可以忽略,不占堆。
static DIRECT: [u16; (DIRECT_MAX - DIRECT_MIN + 1) as usize] = direct();

const fn direct() -> [u16; (DIRECT_MAX - DIRECT_MIN + 1) as usize] {
    let mut out = [u16::MAX; (DIRECT_MAX - DIRECT_MIN + 1) as usize];
    let mut at = 0;
    while at < TABLE.len() {
        let ch = TABLE[at].0 as u32;
        if ch >= DIRECT_MIN && ch <= DIRECT_MAX {
            out[(ch - DIRECT_MIN) as usize] = at as u16;
        }
        at += 1;
    }
    out
}

fn index(ch: char) -> Option<usize> {
    let cp = ch as u32;
    if (DIRECT_MIN..=DIRECT_MAX).contains(&cp) {
        match DIRECT[(cp - DIRECT_MIN) as usize] {
            u16::MAX => None,
            slot => Some(slot as usize),
        }
    } else if cp > DIRECT_MAX {
        TABLE.binary_search_by_key(&ch, |&(c, _, _)| c).ok()
    } else {
        None
    }
}

/// 数据文件本身也参与构建校验;测试从这里读同一份内容。
#[cfg(test)]
const DATA: &str = include_str!("../data/readings.tsv");

/// 这个字能否读成 `unit`。`abbrev` 为真时按前缀匹配(简拼),否则要求整音节相等。
pub fn matches(ch: char, unit: &str, abbrev: bool) -> bool {
    readings(ch).iter().any(|s| {
        if abbrev {
            s.starts_with(unit)
        } else {
            *s == unit
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_unique() {
        assert!(TABLE.windows(2).all(|w| w[0].0 < w[1].0));
    }

    /// 直接下标表必须和二分查找完全等价:区间内逐码点比对,区间外抽查。
    #[test]
    fn direct_index_matches_binary_search() {
        let binary = |ch: char| TABLE.binary_search_by_key(&ch, |&(c, _, _)| c).ok();
        for &(ch, _, _) in TABLE.iter() {
            assert_eq!(index(ch), binary(ch), "表内字 {ch} 不一致");
        }
        for cp in [
            0u32, 0x41, 0x3446, 0x3448, 0x9fce, 0x9fd0, 0xffff, 0x2a6df, 0x10000,
        ] {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            assert_eq!(index(ch), binary(ch), "码点 {cp:#x} 不一致");
        }
        let filled = DIRECT.iter().filter(|&&slot| slot != u16::MAX).count();
        assert_eq!(
            filled,
            TABLE
                .iter()
                .filter(|&&(c, _, _)| {
                    let cp = c as u32;
                    (DIRECT_MIN..=DIRECT_MAX).contains(&cp)
                })
                .count()
        );
    }

    #[test]
    fn polyphones_are_kept() {
        for (ch, want) in [
            ('重', ["chong", "zhong"]),
            ('行', ["hang", "xing"]),
            ('还', ["hai", "huan"]),
            ('般', ["ban", "bo"]),
            ('溺', ["ni", "niao"]),
        ] {
            for s in want {
                assert!(readings(ch).contains(&s), "{ch} 缺读音 {s}");
            }
        }
    }

    #[test]
    fn primary_is_a_subset_of_all() {
        for &(_, all, canon) in TABLE.iter() {
            assert!(!canon.is_empty());
            assert!(canon.iter().all(|s| all.contains(s)));
        }
    }

    #[test]
    fn abbreviated_units_match_by_prefix() {
        assert!(matches('重', "z", true));
        assert!(matches('重', "zh", true));
        assert!(!matches('重', "z", false));
        assert!(matches('重', "zhong", false));
    }

    #[test]
    fn unknown_characters_are_empty() {
        assert!(readings('A').is_empty());
        assert!(readings('1').is_empty());
        assert!(primary('A').is_empty());
    }

    /// 数据文件是唯一来源;这份 FNV-1a 是在压缩前用手写表逐条算出的,任何一条
    /// 读音、顺序或重复被改动都会对不上。
    #[test]
    fn data_file_keeps_the_original_8105_entries() {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in DATA.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        assert_eq!(hash, 0xecde_f281_03ba_5304, "读音表内容变了");
        assert_eq!(DATA.lines().count(), 8105);
        assert_eq!(TABLE.len(), TABLE_LEN);
        assert_eq!(TABLE_LEN, 8105);
    }

    /// 生成的静态表必须和数据文件逐条同序、同内容。
    #[test]
    fn generated_table_matches_data_file() {
        let rows: Vec<&str> = DATA.lines().collect();
        assert_eq!(rows.len(), TABLE.len());
        for (at, (line, &(ch, all, canonical))) in rows.iter().zip(TABLE).enumerate() {
            let mut parts = line.split('\t');
            assert_eq!(
                parts.next(),
                Some(ch.to_string().as_str()),
                "第 {at} 行字不同"
            );
            let want_all: Vec<&str> = parts.next().expect("缺全部读音").split(',').collect();
            let want_primary: Vec<&str> = parts.next().expect("缺规范读音").split(',').collect();
            assert_eq!(all, want_all.as_slice(), "{ch} 全部读音漂移");
            assert_eq!(canonical, want_primary.as_slice(), "{ch} 规范读音漂移");
            assert_eq!(readings(ch), all, "{ch} 运行时全部读音漂移");
            assert_eq!(primary(ch), canonical, "{ch} 运行时规范读音漂移");
        }
    }
}
