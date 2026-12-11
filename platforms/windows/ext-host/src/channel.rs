//! 与服务端的 stdio 通道。出站由所有线程共享,一次写一整行;入站由读线程逐行解码。

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use lueying_ext::proto::link::{ToHost, ToServer, decode};

/// 出站写端。服务端不读时写会阻塞,阻塞的只是调用它的线程,不影响服务端。
#[derive(Clone)]
pub struct Outbound(Arc<Mutex<Writer>>);

struct Writer {
    stdout: std::io::Stdout,
    /// 复用序列化缓冲:补丁与请求在同一线程反复发送,不必每行新分配。
    buffer: Vec<u8>,
}

impl Outbound {
    /// 接管标准输出。
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Writer {
            stdout: std::io::stdout(),
            buffer: Vec::new(),
        })))
    }

    /// 发一条消息;编码或写失败(服务端已关)时返回错误,由调用方决定
    /// 是清理等待条目还是结束进程,不再静默吞掉。
    pub fn send(&self, message: &ToServer) -> Result<(), String> {
        let mut writer = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Writer { stdout, buffer } = &mut *writer;
        buffer.clear();
        serde_json::to_writer(&mut *buffer, message)
            .map_err(|error| format!("协议编码失败: {error}"))?;
        stdout
            .write_all(buffer)
            .and_then(|()| stdout.write_all(b"\n"))
            .and_then(|()| stdout.flush())
            .map_err(|error| format!("写标准输出失败: {error}"))
    }
}

/// 逐行读标准输入直到 EOF(服务端关闭即宿主退出)。坏行记到标准错误后跳过。
pub fn read_lines(mut each: impl FnMut(ToHost)) {
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else {
            return;
        };
        match decode::<ToHost>(&line) {
            Ok(message) => each(message),
            Err(error) => eprintln!("扩展宿主收到坏行: {error}"),
        }
    }
}
