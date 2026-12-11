//! 测试用的确定性伪随机源;属性测试重复跑同一组种子。

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub(crate) fn next_u32(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        self.next_u32() as usize % bound
    }

    pub(crate) fn byte(&mut self) -> u8 {
        self.next_u32() as u8
    }
}
