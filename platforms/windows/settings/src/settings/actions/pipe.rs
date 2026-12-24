use std::io::{self, ErrorKind};
use std::time::Duration;

use super::receipts;
use lueying_protocol::{
    CapabilitySet, Reply, Request, V6Intent, V6Reply, V6Request, decode, encode, pipe_name_v6,
    take_frame,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows::Win32::Foundation::ERROR_PIPE_BUSY;

// 设置操作可能会读写用户词库，沿用服务端交互操作的 10 秒等待预算。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 在后台线程调用。超时时关闭这一次的管道，下一次请求重新连接。
fn send(request: &Request) -> io::Result<Reply> {
    if !matches!(
        request,
        Request::Status
            | Request::ReloadConfig
            | Request::FuzzyStats
            | Request::ExportUser
            | Request::ImportUser { .. }
    ) {
        return Err(io::Error::new(ErrorKind::Unsupported, "设置窗不支持此操作"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    runtime.block_on(round_trip(&pipe_name_v6(), request))
}

pub fn call(request: &Request) -> io::Result<Reply> {
    receipts::checked(request, send(request)?)
}

pub(super) fn export(path: &std::path::Path) -> io::Result<()> {
    receipts::export(path, send(&Request::ExportUser))
}

pub(super) fn import(text: &str) -> receipts::Import {
    receipts::import(text, send)
}

async fn round_trip(name: &str, request: &Request) -> io::Result<Reply> {
    tokio::time::timeout(REQUEST_TIMEOUT, exchange(name, request))
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "输入法服务响应超时"))?
}

async fn exchange(name: &str, request: &Request) -> io::Result<Reply> {
    let mut pipe = ClientOptions::new().open(name).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            io::Error::new(
                ErrorKind::NotFound,
                "未找到输入法 v6 服务，请检查服务是否运行及版本是否匹配",
            )
        } else if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) {
            io::Error::new(ErrorKind::WouldBlock, "输入法服务正忙，请稍后再试")
        } else {
            error
        }
    })?;
    // 每次新连接使用不同会话，避免前一连接尚未清理导致所有权冲突。
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let session = (u64::from(std::process::id()) << 32)
        | u64::from(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    // v6 的 Status 虽然是 Read，也走 Manage 意图。
    let required = request.required_capabilities().union(CapabilitySet::MANAGE);
    let hello = V6Request::hello(session, "lueying-settings.exe", required);
    let ticket = receipts::hello_ticket(transact(&mut pipe, &hello).await?, session, required)?;
    let dispatch = V6Request::dispatch(ticket, 1, V6Intent::Manage, request.clone());
    receipts::dispatched(transact(&mut pipe, &dispatch).await?, ticket)
}

async fn transact(pipe: &mut NamedPipeClient, request: &V6Request) -> io::Result<V6Reply> {
    let frame = encode(request).map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
    pipe.write_all(&frame).await?;
    let mut pending = Vec::new();
    loop {
        if let Some(body) = take_frame(&mut pending)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?
        {
            return decode(&body).map_err(|error| {
                io::Error::new(ErrorKind::InvalidData, format!("服务回执解码失败：{error}"))
            });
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

    async fn receive(server: &mut tokio::net::windows::named_pipe::NamedPipeServer) -> V6Request {
        let mut pending = Vec::new();
        loop {
            if let Some(body) = take_frame(&mut pending).unwrap() {
                return decode(&body).unwrap();
            }
            assert_ne!(server.read_buf(&mut pending).await.unwrap(), 0);
        }
    }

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
            assert!(matches!(
                receive(&mut server).await,
                V6Request::Hello { .. }
            ));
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
            let V6Request::Hello {
                session,
                host,
                requested,
            } = receive(&mut server).await
            else {
                panic!()
            };
            let mut service = lueying_protocol::V6Server::default();
            let hello = service.accept(
                lueying_protocol::V6_PROTOCOL_VERSION,
                session,
                &host,
                requested,
            );
            server.write_all(&encode(&hello).unwrap()).await.unwrap();
            let V6Request::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            } = receive(&mut server).await
            else {
                panic!()
            };
            assert!(matches!(body, Request::Status));
            let reply = service.dispatch(
                &previous,
                next_seq,
                intent,
                &body,
                Reply {
                    status: Some(lueying_protocol::EngineStatus {
                        dict_source: "v1".into(),
                        server_version: "test".into(),
                        ..Default::default()
                    }),
                    ..Reply::default()
                },
            );
            server.write_all(&encode(&reply).unwrap()).await.unwrap();
            let reply =
                receipts::checked(&Request::Status, healthy.await.unwrap().unwrap()).unwrap();
            assert_eq!(reply.status.unwrap().server_version, "test");
        });
    }
}
