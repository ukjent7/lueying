//! 原生扩展行协议属性测试。
//!
//! 历史 bug `3c11be9b`:一次写多行、或行尾没写全,会让对端 `read_line`
//! 把两次请求粘在一起。这里用随机单行载荷与故意短写的 writer 复现边界。

use std::io::{BufRead, BufReader, Cursor, Write};

use crate::test_support::Rng;

use super::write_request;

/// 每次只写一小段的 writer,逼 `write_all` 走多次 write。
struct ChunkWriter {
    data: Vec<u8>,
    chunk: usize,
}

impl Write for ChunkWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let count = buf.len().min(self.chunk.max(1));
        self.data.extend_from_slice(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn single_line_payloads_keep_one_to_one_order_and_lf() {
    for seed in 0..32 {
        let mut rng = Rng::new(seed);
        let mut writer = ChunkWriter {
            data: Vec::new(),
            chunk: 1 + rng.below(7),
        };
        let mut payloads = Vec::new();
        for _ in 0..50 {
            let payload = rng.ascii(40);
            write_request(&mut writer, &payload).expect("写请求");
            payloads.push(payload);
        }
        let mut reader = BufReader::new(Cursor::new(writer.data));
        for expected in &payloads {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).expect("读行") > 0, "少了一行");
            assert!(line.ends_with('\n'), "行尾缺 LF: {line:?}");
            assert_eq!(&line[..line.len() - 1], expected, "行被粘住或顺序错");
        }
        let mut extra = String::new();
        assert_eq!(reader.read_line(&mut extra).expect("读尾"), 0);
        assert!(extra.is_empty(), "多出一行: {extra:?}");
    }
}

#[test]
fn empty_payload_is_still_one_lf_line() {
    let mut writer = ChunkWriter {
        data: Vec::new(),
        chunk: 1,
    };
    write_request(&mut writer, "").expect("写空请求");
    assert_eq!(writer.data, b"\n");
    let mut reader = BufReader::new(Cursor::new(writer.data));
    let mut line = String::new();
    assert_eq!(reader.read_line(&mut line).expect("读行"), 1);
    assert_eq!(line, "\n");
}
