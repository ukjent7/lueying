//! 测试用的确定性伪随机源;没有外部依赖,失败可复现。
//!
//! 同一个 seed 在任意机器上给出同一串值,属性测试挂了把 seed 抄进复现用例即可。

/// SplitMix64;只服务测试,不用于安全场景。
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// `0..bound`;bound 为 0 时返回 0。
    pub(crate) fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next() % bound as u64) as usize
        }
    }

    pub(crate) fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[self.below(values.len())]
    }

    pub(crate) fn bool(&mut self) -> bool {
        self.next() & 1 == 1
    }

    /// 可见 ASCII 串,长度 `0..=max`;不含换行,单行协议测试用。
    #[cfg(feature = "host")]
    pub(crate) fn ascii(&mut self, max: usize) -> String {
        const ALPHABET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 _-.:/\\\r";
        let len = self.below(max.saturating_add(1));
        (0..len)
            .map(|_| ALPHABET[self.below(ALPHABET.len())] as char)
            .collect()
    }

    /// 任意字节,长度 `0..=max`;二进制块测试用。
    pub(crate) fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max.saturating_add(1));
        (0..len).map(|_| self.next() as u8).collect()
    }
}
