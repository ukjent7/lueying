//! Check server-side denials on an authenticated non-tool connection.
use lueying_protocol::{
    CapabilitySet, Request, V6Intent, V6Reply, V6Request, V6Status, client, decode, encode,
    pipe_name_v6, read_frame,
};
use std::io::Write;

fn probe(body: Request) -> Result<(), String> {
    let mut pipe = client::open_pipe(&pipe_name_v6()).map_err(|e| e.to_string())?;
    let requested = body.required_capabilities().union(CapabilitySet::MANAGE);
    let mut c = client::Client::hello(&mut pipe, "lueying-win-e2e.exe", requested)
        .map_err(|e| e.to_string())?;
    let ticket = c.ticket().map_err(|e| e.to_string())?;
    if ticket.allows(CapabilitySet::MANAGE) {
        return Err("非工具进程获得了管理权限".into());
    }
    c.dispatch(Request::Sync {
        session: ticket.session_id,
    })
    .map_err(|e| format!("基础输入失败: {e}"))?;
    let previous = c.ticket().map_err(|e| e.to_string())?;
    // Deliberately bypass the client's local permission check for this negative test.
    let seq = previous.request_seq + 1;
    let name = body.kind();
    let req = V6Request::dispatch(previous, seq, V6Intent::Manage, body);
    pipe.write_all(&encode(&req).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let frame: V6Reply =
        decode(&read_frame(&mut pipe).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    if frame.seq != seq
        || frame.status != V6Status::Denied
        || frame.ticket.is_some()
        || frame.reply.is_some()
        || !frame.actions.is_empty()
        || frame.deletion.is_some()
    {
        return Err(format!("非工具请求 {name} 未得到明确的 v6 拒绝"));
    }
    Ok(())
}

pub(super) fn check() -> Result<String, String> {
    probe(Request::ExportUser)?;
    probe(Request::Status)?;
    Ok("## 管道授权门\n\n非工具进程可同步输入状态，ExportUser 与 Status 均被 v6 拒绝。".into())
}
