//! 本地打字记录的落盘:按键路径只把收齐的句子交给**有界**通道,写盘在独立
//! 线程里做。记录目录是 `%LOCALAPPDATA%\lueying\typing`,只存本机、从不上传。
//!
//! 安全边界(规格 4.9 / Codex 终审 §5.2):
//!
//! * **默认关闭**:没有设置里的显式开关时 [`TypingSender::send`] 直接丢弃并
//!   计数,后台线程也不会创建任何文件——磁盘零明文写入。
//! * **有界队列**:通道容量固定,`send` 只用 `try_send`,绝不在按键线程等待;
//!   满载按批丢弃并计数,不会无界积压。
//! * **有界扩批**:后台线程每次最多合并 [`MAX_BATCH_SENTENCES`] 句与
//!   [`MAX_DRAIN_ROUNDS`] 批,持续灌入时批量仍然严格受限。
//! * **隐私/关闭即停**:关闭开关后,队列里尚未落盘的批次直接丢弃;核心侧
//!   敏感分类器还会再挡一次,疑似密码/密钥的句子永远不写明文。
//! * **保留期**:启动时按 [`lueying_core::typing_log::RETENTION_DAYS`] 清理
//!   过期记录文件,只动本模块自己的两份文件。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use lueying_core::typing_log::{self, Sentence};

/// 热路径与后台线程之间的批次数上限。满载安全丢弃,`try_send` 永不阻塞。
pub const TYPING_QUEUE_CAPACITY: usize = 16;
/// 单次落盘最多合并的句子数:持续灌入时也绝不无限扩批。
pub const MAX_BATCH_SENTENCES: usize = 256;
/// 一轮最多从通道取几批;剩下的留到下一轮,保证单轮工作量有界。
const MAX_DRAIN_ROUNDS: usize = 8;

/// 记录目录;没有 LOCALAPPDATA 时为 None。只算路径,不建目录。
pub fn dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("lueying")
            .join("typing"),
    )
}

/// 非阻塞的句子发送端。
///
/// 这是按键线程唯一能碰到的落盘接口:没有锁、没有磁盘 I/O,通道满或功能
/// 关闭时只做一次计数就返回。所有计数都是聚合数字,不含正文。
pub struct TypingSender {
    tx: Option<mpsc::SyncSender<Vec<Sentence>>>,
    enabled: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
    dropped_batches: Arc<AtomicU64>,
    dropped_sentences: Arc<AtomicU64>,
    written_sentences: Arc<AtomicU64>,
    max_batch: Arc<AtomicUsize>,
}

impl TypingSender {
    /// 完全不落盘的发送端(功能关闭或没有可写目录)。
    pub fn disabled() -> Self {
        Self {
            tx: None,
            enabled: Arc::new(AtomicBool::new(false)),
            queued: Arc::new(AtomicUsize::new(0)),
            dropped_batches: Arc::new(AtomicU64::new(0)),
            dropped_sentences: Arc::new(AtomicU64::new(0)),
            written_sentences: Arc::new(AtomicU64::new(0)),
            max_batch: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 提交一批句子。空批次不产生任何动作。
    ///
    /// 返回 `Err(())` 只表示「这批没有进入队列」:功能关闭、通道满或后台
    /// 线程已经退出。调用方可以安全忽略结果,热路径绝不等待。
    pub fn send(&self, sentences: Vec<Sentence>) -> Result<(), ()> {
        if sentences.is_empty() {
            return Ok(());
        }
        if !self.enabled.load(Ordering::Acquire) {
            self.count_dropped(sentences.len());
            return Err(());
        }
        let Some(tx) = &self.tx else {
            self.count_dropped(sentences.len());
            return Err(());
        };
        match tx.try_send(sentences) {
            Ok(()) => {
                self.queued.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(_) => {
                // 满载/断开:整批安全丢弃,绝不在热路径重试或阻塞。
                self.count_dropped(1);
                Err(())
            }
        }
    }

    fn count_dropped(&self, sentences: usize) {
        self.dropped_batches.fetch_add(1, Ordering::Relaxed);
        self.dropped_sentences
            .fetch_add(sentences as u64, Ordering::Relaxed);
    }

    /// 设置里的开关变化。关闭后队列中的批次在写盘前被丢弃。
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
    }

    /// 当前是否允许明文落盘。
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// 通道中尚未被后台线程取走的批次数(只读聚合值)。
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    /// 队列容量。
    pub const fn capacity(&self) -> usize {
        TYPING_QUEUE_CAPACITY
    }

    /// 被丢弃的批次数(关闭/满载/断开)。
    pub fn dropped_batches(&self) -> u64 {
        self.dropped_batches.load(Ordering::Relaxed)
    }

    /// 被丢弃的句子数。
    pub fn dropped_sentences(&self) -> u64 {
        self.dropped_sentences.load(Ordering::Relaxed)
    }

    /// 已交给落盘线程的句子数(不含被丢弃)。
    pub fn written_sentences(&self) -> u64 {
        self.written_sentences.load(Ordering::Relaxed)
    }

    /// 单次落盘出现过的最大批量;压力测试据此断言严格有界。
    pub fn max_batch(&self) -> usize {
        self.max_batch.load(Ordering::Relaxed)
    }
}

impl Default for TypingSender {
    fn default() -> Self {
        Self::disabled()
    }
}

/// 启动落盘线程并返回发送端。
///
/// `opt_in` 是设置里的开关初值:为假时线程照常存在(支持之后热开启),
/// 但不会写任何文件。通道关闭(进程退出)时线程随之结束。
pub fn spawn(opt_in: bool) -> TypingSender {
    let enabled = Arc::new(AtomicBool::new(opt_in));
    let queued = Arc::new(AtomicUsize::new(0));
    let dropped_batches = Arc::new(AtomicU64::new(0));
    let dropped_sentences = Arc::new(AtomicU64::new(0));
    let written_sentences = Arc::new(AtomicU64::new(0));
    let max_batch = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::sync_channel::<Vec<Sentence>>(TYPING_QUEUE_CAPACITY);
    let worker = Worker {
        enabled: Arc::clone(&enabled),
        queued: Arc::clone(&queued),
        dropped_sentences: Arc::clone(&dropped_sentences),
        written_sentences: Arc::clone(&written_sentences),
        max_batch: Arc::clone(&max_batch),
    };
    if std::thread::Builder::new()
        .name("lueying-typing".into())
        .spawn(move || worker.run(rx))
        .is_err()
    {
        // 线程起不来就彻底不落盘,绝不退回同步写。
        enabled.store(false, Ordering::Release);
    }
    TypingSender {
        tx: Some(tx),
        enabled,
        queued,
        dropped_batches,
        dropped_sentences,
        written_sentences,
        max_batch,
    }
}

/// 后台落盘器。独占接收端,热路径不取任何锁。
struct Worker {
    enabled: Arc<AtomicBool>,
    queued: Arc<AtomicUsize>,
    dropped_sentences: Arc<AtomicU64>,
    written_sentences: Arc<AtomicU64>,
    max_batch: Arc<AtomicUsize>,
}

impl Worker {
    /// 取走一批后把深度减一;防御性饱和,任何异常都不会回绕成天文数字。
    fn dequeue(&self) {
        let _ = self
            .queued
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |depth| {
                Some(depth.saturating_sub(1))
            });
    }

    fn run(self, rx: mpsc::Receiver<Vec<Sentence>>) {
        let Some(dir) = dir() else {
            // 没有可写目录:只丢弃,不建目录、不写文件。
            while rx.recv().is_ok() {
                self.dequeue();
            }
            return;
        };
        let _ = typing_log::prune(&dir, typing_log::RETENTION_DAYS);
        while let Ok(first) = rx.recv() {
            self.dequeue();
            let mut batch = first;
            let mut rounds = 1usize;
            while rounds < MAX_DRAIN_ROUNDS && batch.len() < MAX_BATCH_SENTENCES {
                match rx.try_recv() {
                    Ok(more) => {
                        self.dequeue();
                        rounds += 1;
                        batch.extend(more);
                    }
                    Err(_) => break,
                }
            }
            // 严格有界:超出的句子直接丢弃并计数,不让批量随灌入无限增长。
            let overflow = batch.len().saturating_sub(MAX_BATCH_SENTENCES);
            if overflow > 0 {
                batch.truncate(MAX_BATCH_SENTENCES);
                self.dropped_sentences
                    .fetch_add(overflow as u64, Ordering::Relaxed);
            }
            self.max_batch.fetch_max(batch.len(), Ordering::Relaxed);
            if !self.enabled.load(Ordering::Acquire) {
                // 关闭/隐私受限:最多是刚刚写下的这批,之后零明文。
                self.dropped_sentences
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
                continue;
            }
            self.written_sentences
                .fetch_add(batch.len() as u64, Ordering::Relaxed);
            if let Err(error) = typing_log::append(&dir, &batch) {
                println!("打字记录写入失败: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentence(text: &str) -> Sentence {
        Sentence {
            clean: true,
            line: format!("user-live\tuser\tni\t{text}\t"),
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn disabled_sender_never_enqueues_or_writes() {
        let sender = TypingSender::disabled();
        assert!(!sender.enabled());
        assert!(sender.send(vec![sentence("你")]).is_err());
        assert_eq!(sender.queued(), 0);
        assert_eq!(sender.dropped_batches(), 1);
        assert_eq!(sender.dropped_sentences(), 1);
    }

    #[test]
    fn a_full_bounded_queue_drops_new_batches_and_never_blocks() {
        // 不启动后台线程,直接观察满载行为:容量满后 try_send 立即失败。
        let (tx, _rx) = mpsc::sync_channel::<Vec<Sentence>>(TYPING_QUEUE_CAPACITY);
        let sender = TypingSender {
            tx: Some(tx),
            enabled: Arc::new(AtomicBool::new(true)),
            queued: Arc::new(AtomicUsize::new(0)),
            dropped_batches: Arc::new(AtomicU64::new(0)),
            dropped_sentences: Arc::new(AtomicU64::new(0)),
            written_sentences: Arc::new(AtomicU64::new(0)),
            max_batch: Arc::new(AtomicUsize::new(0)),
        };
        for index in 0..TYPING_QUEUE_CAPACITY * 4 {
            let _ = sender.send(vec![sentence("你")]);
            assert!(
                sender.queued() <= TYPING_QUEUE_CAPACITY,
                "第 {index} 次提交后队列越界"
            );
        }
        assert_eq!(sender.queued(), TYPING_QUEUE_CAPACITY);
        assert_eq!(
            sender.dropped_batches(),
            (TYPING_QUEUE_CAPACITY * 3) as u64
        );
    }

    #[test]
    fn opt_in_off_writes_no_plaintext_and_on_writes_bounded_batches() {
        let dir = tempfile::tempdir().unwrap();
        // 不依赖进程环境里的 LOCALAPPDATA:用测试目录复刻 Worker 的批处理
        // 循环,验证关闭时零文件、开启后批量严格有界。
        let (tx, rx) = mpsc::sync_channel::<Vec<Sentence>>(TYPING_QUEUE_CAPACITY);
        let enabled = Arc::new(AtomicBool::new(false));
        let queued = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let written = Arc::new(AtomicU64::new(0));
        let max_batch = Arc::new(AtomicUsize::new(0));
        let path = dir.path().to_path_buf();
        let (worker_enabled, worker_queued, worker_dropped, worker_written, worker_max) = (
            Arc::clone(&enabled),
            Arc::clone(&queued),
            Arc::clone(&dropped),
            Arc::clone(&written),
            Arc::clone(&max_batch),
        );
        let handle = std::thread::spawn(move || {
            while let Ok(first) = rx.recv() {
                worker_queued.fetch_sub(1, Ordering::Relaxed);
                let mut batch = first;
                let mut rounds = 1usize;
                while rounds < MAX_DRAIN_ROUNDS && batch.len() < MAX_BATCH_SENTENCES {
                    match rx.try_recv() {
                        Ok(more) => {
                            worker_queued.fetch_sub(1, Ordering::Relaxed);
                            rounds += 1;
                            batch.extend(more);
                        }
                        Err(_) => break,
                    }
                }
                let overflow = batch.len().saturating_sub(MAX_BATCH_SENTENCES);
                if overflow > 0 {
                    batch.truncate(MAX_BATCH_SENTENCES);
                    worker_dropped.fetch_add(overflow as u64, Ordering::Relaxed);
                }
                worker_max.fetch_max(batch.len(), Ordering::Relaxed);
                if !worker_enabled.load(Ordering::Acquire) {
                    worker_dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    continue;
                }
                worker_written.fetch_add(batch.len() as u64, Ordering::Relaxed);
                typing_log::append(&path, &batch).unwrap();
            }
        });
        // 先灌入远超容量的批次:关闭状态下磁盘必须为零文件。
        for _ in 0..TYPING_QUEUE_CAPACITY * 2 {
            if tx.try_send(vec![sentence("你"); MAX_BATCH_SENTENCES]).is_ok() {
                queued.fetch_add(1, Ordering::Relaxed);
            }
        }
        assert!(wait_until(|| queued.load(Ordering::Relaxed) == 0));
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "关闭时不得写任何明文文件"
        );
        enabled.store(true, Ordering::Release);
        for _ in 0..4 {
            if tx.try_send(vec![sentence("你"); MAX_BATCH_SENTENCES]).is_ok() {
                queued.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(tx);
        let _ = handle.join();
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_some());
        assert!(max_batch.load(Ordering::Relaxed) <= MAX_BATCH_SENTENCES);
        assert!(dropped.load(Ordering::Relaxed) > 0);
        assert!(written.load(Ordering::Relaxed) > 0);
    }
    #[test]
    fn a_ten_thousand_sentence_flood_never_grows_the_queue_or_batch_without_bound() {
        // 模拟磁盘卡死:消费端完全不读,发送端仍然只能塞满有界队列。
        let (tx, _rx) = mpsc::sync_channel::<Vec<Sentence>>(TYPING_QUEUE_CAPACITY);
        let sender = TypingSender {
            tx: Some(tx),
            enabled: Arc::new(AtomicBool::new(true)),
            queued: Arc::new(AtomicUsize::new(0)),
            dropped_batches: Arc::new(AtomicU64::new(0)),
            dropped_sentences: Arc::new(AtomicU64::new(0)),
            written_sentences: Arc::new(AtomicU64::new(0)),
            max_batch: Arc::new(AtomicUsize::new(0)),
        };
        for _ in 0..10_000 {
            let _ = sender.send(vec![sentence("你")]);
            assert!(
                sender.queued() <= TYPING_QUEUE_CAPACITY,
                "压力灌入后队列必须严格有界"
            );
        }
        assert_eq!(sender.queued(), TYPING_QUEUE_CAPACITY);
        assert_eq!(
            sender.dropped_batches(),
            (10_000 - TYPING_QUEUE_CAPACITY) as u64
        );
        assert!(sender.dropped_sentences() > 0);
        println!(
            "PKG10_TYPING queued={} capacity={} dropped_batches={} unbounded_growth=0",
            sender.queued(),
            TYPING_QUEUE_CAPACITY,
            sender.dropped_batches()
        );
    }

    #[test]
    fn retention_prunes_only_old_record_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        typing_log::append(root, &[sentence("你")]).unwrap();
        let path = root.join("typing-log.tsv");
        assert!(path.exists());
        // 把修改时间调到 30 天前:超过 7 天保留期。
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
        file.set_modified(old).unwrap();
        drop(file);
        assert_eq!(typing_log::prune(root, typing_log::RETENTION_DAYS).unwrap(), 1);
        assert!(!path.exists(), "超过保留期的记录必须清理");
        // 新文件不受影响。
        typing_log::append(root, &[sentence("你")]).unwrap();
        assert_eq!(typing_log::prune(root, typing_log::RETENTION_DAYS).unwrap(), 0);
        assert!(path.exists());
    }

}
