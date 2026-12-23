use std::io::{self, ErrorKind};
use std::time::Duration;

use lueying_protocol::{Reply, Request, decode, encode, pipe_name, take_frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use windows::Win32::Foundation::ERROR_PIPE_BUSY;

// 设置操作可能会读写用户词库，沿用服务端交互操作的 10 秒等待预算。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 在后台线程调用。超时时关闭这一次的管道，下一次请求重新连接。
pub fn call(request: &Request) -> io::Result<Reply> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let reply = runtime.block_on(round_trip(&pipe_name(), request))?;
    // Never overwrite a user's export or report an import if the server rejected it.
    if matches!(request, Request::ExportUser | Request::ImportUser { .. })
        && let Some(error) = reply.ext.as_ref().filter(|ext| !ext.ok)
    {
        return Err(io::Error::new(ErrorKind::Unsupported, error.error.clone()));
    }
    Ok(reply)
}

async fn round_trip(name: &str, request: &Request) -> io::Result<Reply> {
    tokio::time::timeout(REQUEST_TIMEOUT, exchange(name, request))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "输入法服务响应超时"))?
}

async fn exchange(name: &str, request: &Request) -> io::Result<Reply> {
    let mut pipe = ClientOptions::new().open(name).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            io::Error::new(ErrorKind::NotFound, "输入法服务未运行")
        } else if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) {
            io::Error::new(ErrorKind::WouldBlock, "输入法服务正忙，请稍后再试")
        } else {
            error
        }
    })?;
    let frame = encode(request).map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
    pipe.write_all(&frame).await?;
    let mut pending = Vec::new();
    loop {
        if let Some(body) = take_frame(&mut pending)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?
        {
            return decode(&body).map_err(|error| io::Error::new(ErrorKind::InvalidData, error));
        }
        if pipe.read_buf(&mut pending).await? == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "输入法服务中断了连接",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::ServerOptions;

    #[test]
    fn stalled_server_releases_the_connection_and_allows_the_next_request() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let name = format!(
                r"\\.\pipe\lueying-settings-timeout-test-{}",
                std::process::id()
            );
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)
                .unwrap();
            let client_name = name.clone();
            let stalled =
                tokio::spawn(async move { round_trip(&client_name, &Request::Status).await });
            tokio::time::timeout(REQUEST_TIMEOUT, server.connect())
                .await
                .unwrap()
                .unwrap();
            let frame = encode(&Request::Status).unwrap();
            let mut request = vec![0; frame.len()];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, frame);
            assert_eq!(
                stalled.await.unwrap().unwrap_err().kind(),
                ErrorKind::TimedOut
            );

            let mut extra = [0];
            let end = tokio::time::timeout(REQUEST_TIMEOUT, server.read(&mut extra))
                .await
                .expect("超时后客户端应关闭管道");
            match end {
                Ok(0) => {}
                Err(error) if error.kind() == ErrorKind::BrokenPipe => {}
                result => panic!("管道仍可读取：{result:?}"),
            }
            server.disconnect().unwrap();
            let healthy = tokio::spawn(async move { round_trip(&name, &Request::Status).await });
            tokio::time::timeout(REQUEST_TIMEOUT, server.connect())
                .await
                .unwrap()
                .unwrap();
            server.read_exact(&mut request).await.unwrap();
            server
                .write_all(
                    &encode(&Reply {
                        chinese: true,
                        ..Reply::default()
                    })
                    .unwrap(),
                )
                .await
                .unwrap();
            assert!(healthy.await.unwrap().unwrap().chinese);
        });
    }
}
