//! 外层 Accepted 只确认分发。业务回执必须与操作相符，模式位和词库总数都不能作证。
use lueying_protocol::{CapabilitySet, Reply, Request, V6Reply, V6Status, V6Ticket};
use std::io::{self, ErrorKind, Write};
use std::path::Path;

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.to_owned())
}

fn accepted(frame: V6Reply, seq: u64) -> io::Result<(V6Ticket, Reply)> {
    match frame.effective_status() {
        V6Status::Denied => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "服务拒绝请求，请检查握手和管理权限",
            ));
        }
        V6Status::Accepted if frame.seq == seq => {}
        status => {
            return Err(invalid(&format!(
                "服务回执异常或结果未确认：{status:?}，序号 {}",
                frame.seq
            )));
        }
    }
    match (frame.ticket, frame.reply) {
        (Some(ticket), Some(reply)) if ticket.request_seq == seq => Ok((ticket, reply)),
        _ => Err(invalid("服务回执缺失或票据序号不符")),
    }
}

pub(super) fn hello_ticket(
    frame: V6Reply,
    session: u64,
    required: CapabilitySet,
) -> io::Result<V6Ticket> {
    let (ticket, _) = accepted(frame, 0)?;
    if ticket.session_id != session {
        return Err(invalid("服务握手会话不符"));
    }
    if !ticket.allows(required) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "服务拒绝授予所需权限，请检查设置窗安装位置和登录身份",
        ));
    }
    Ok(ticket)
}

pub(super) fn dispatched(frame: V6Reply, previous: V6Ticket) -> io::Result<Reply> {
    let (ticket, reply) = accepted(frame, 1)?;
    if ticket.connection_id != previous.connection_id
        || ticket.instance_gen != previous.instance_gen
        || ticket.session_id != previous.session_id
        || ticket.capability_mask != previous.capability_mask
    {
        return Err(invalid("服务回执与握手票据不符"));
    }
    Ok(reply)
}

fn committed(reply: &Reply) -> Option<usize> {
    reply.ext.as_ref()?.value["committed"]
        .as_u64()?
        .try_into()
        .ok()
}

pub(super) fn checked(request: &Request, reply: Reply) -> io::Result<Reply> {
    if let Some(ext) = &reply.ext {
        if !ext.ok {
            // 旧协议 unsupported_reply 与 V1 退役分支均为失败 + Null。
            // 显式重载失败另带 reloaded:false，保留应用错误和原始原因。
            let kind = if ext.value.is_null() && !ext.error.trim().is_empty() {
                ErrorKind::Unsupported
            } else {
                ErrorKind::Other
            };
            return Err(io::Error::new(
                kind,
                format!("服务未执行 {}：{}", request.kind(), ext.error),
            ));
        }
        if !ext.error.is_empty() {
            return Err(invalid("服务回执同时包含成功和错误"));
        }
    } else if reply.status.is_none() && reply.user.is_empty() && reply.groups.is_empty() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "服务拒绝请求或未返回操作回执",
        ));
    }
    let value = reply.ext.as_ref().map(|ext| &ext.value);
    let valid = match request {
        Request::Status => reply.status.as_ref().is_some_and(|s| {
            !s.server_version.trim().is_empty() && !s.dict_source.trim().is_empty()
        }),
        Request::ReloadConfig => reply.ext.as_ref().is_some_and(|e| e.confirms_reload()),
        Request::FuzzyStats => !reply.groups.is_empty() || value.is_some_and(|v| v["groups"] == 0),
        Request::ExportUser => {
            value.is_some_and(|v| {
                v["format"] == "user.tsv" && v["records"] == reply.user.lines().count()
            }) && crate::dict_import::valid_export(&reply.user)
        }
        Request::ImportUser { text } => {
            committed(&reply).is_some_and(|n| n > 0 && n <= text.lines().count())
        }
        _ => false,
    };
    if !valid {
        return Err(invalid(&format!("{} 回执缺失或内容无效", request.kind())));
    }
    Ok(reply)
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(invalid("拒绝写入空导出"));
    }
    let dir = path.parent().ok_or_else(|| invalid("没有导出目录"))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn export(path: &Path, reply: io::Result<Reply>) -> io::Result<()> {
    let reply = checked(&Request::ExportUser, reply?)?;
    atomic_write(path, reply.user.as_bytes())
}

pub(super) struct Import {
    pub last: Option<Reply>,
    pub count: usize,
    pub failure: Option<io::Error>,
}

pub(super) fn import(text: &str, mut send: impl FnMut(&Request) -> io::Result<Reply>) -> Import {
    let mut result = Import {
        last: None,
        count: 0,
        failure: None,
    };
    if text.trim().is_empty() {
        result.failure = Some(invalid("没有可导入的词条"));
        return result;
    }
    // 单帧上限 1 MiB，留一半给协议开销。
    for chunk in crate::dict_import::split(text, 512 * 1024) {
        let request = Request::ImportUser {
            text: chunk.to_owned(),
        };
        match send(&request).and_then(|r| checked(&request, r)) {
            Ok(reply) => {
                let count = committed(&reply).expect("已验证提交数");
                result.count += count;
                result.last = Some(reply);
                if count != chunk.lines().count() {
                    result.failure = Some(invalid("服务只确认了部分词条"));
                    break;
                }
            }
            Err(error) => {
                result.failure = Some(error);
                break;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_protocol::{
        EngineStatus, ExtReply, V6_PROTOCOL_VERSION, V6Intent, V6Server, decode, encode,
    };
    use serde_json::json;
    use std::fs;

    const ROW: &str = "p\tni'hao\t你好\n";

    fn success(value: serde_json::Value) -> Reply {
        Reply {
            ext: Some(ExtReply {
                ok: true,
                value,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn denied() -> Reply {
        Reply {
            chinese: true,
            fullwidth: true,
            ..Default::default()
        }
    }

    fn unsupported() -> Reply {
        Reply {
            ext: Some(ExtReply {
                error: "V1 不支持旧词库管理请求".into(),
                ..Default::default()
            }),
            ..denied()
        }
    }

    #[test]
    fn rejected_or_invalid_exports_preserve_bytes_and_create_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sentinel");
        let sentinel = b"\x00\xffexisting\r\n";
        fs::write(&path, sentinel).unwrap();
        let receipt = success(json!({"format":"user.tsv","records":1}));
        for (reply, kind) in [
            (denied(), ErrorKind::PermissionDenied),
            (unsupported(), ErrorKind::Unsupported),
            (receipt.clone(), ErrorKind::InvalidData),
            (
                Reply {
                    user: "invalid".into(),
                    ..receipt.clone()
                },
                ErrorKind::InvalidData,
            ),
            (
                Reply {
                    user: ROW.repeat(2),
                    ..receipt.clone()
                },
                ErrorKind::InvalidData,
            ),
            (
                Reply {
                    user: ROW.into(),
                    ..denied()
                },
                ErrorKind::InvalidData,
            ),
        ] {
            let e = export(&path, Ok(reply.clone())).unwrap_err();
            assert_eq!(e.kind(), kind);
            if kind == ErrorKind::Unsupported {
                assert!(e.to_string().contains("V1 不支持"));
            }
            assert!(export(&dir.path().join("missing"), Ok(reply)).is_err());
            assert_eq!(fs::read(&path).unwrap(), sentinel);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::UnexpectedEof,
            ErrorKind::InvalidData,
        ] {
            assert_eq!(export(&path, Err(kind.into())).unwrap_err().kind(), kind);
            assert_eq!(fs::read(&path).unwrap(), sentinel);
        }
        export(
            &path,
            Ok(Reply {
                user: ROW.into(),
                ..receipt
            }),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), ROW);
        assert!(atomic_write(dir.path(), b"cannot replace directory").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ROW);
    }

    #[test]
    fn import_counts_only_confirmed_commits() {
        for reply in [
            denied(),
            unsupported(),
            Reply::default(),
            Reply {
                user_entries: 42,
                ..Default::default()
            },
            success(json!({})),
            success(json!({"committed":0})),
            success(json!({"committed":2})),
        ] {
            let result = import(ROW, |_| Ok(reply.clone()));
            assert!(result.failure.is_some() && result.last.is_none());
            assert_eq!(result.count, 0);
        }
        assert!(import("", |_| panic!()).failure.is_some());
        let one = || success(json!({"committed":1}));
        let result = import(ROW, |_| Ok(one()));
        assert!(result.failure.is_none());
        assert_eq!(result.count, 1);
        let partial = import(&ROW.repeat(2), |_| Ok(one()));
        assert!(partial.failure.is_some());
        assert_eq!(partial.count, 1);
        let mut responses = [one(), denied()].into_iter();
        let chunks = import(&format!("{}\n{ROW}", "a".repeat(512 * 1024)), |_| {
            Ok(responses.next().unwrap())
        });
        assert_eq!(chunks.count, 1);
        assert_eq!(chunks.failure.unwrap().kind(), ErrorKind::PermissionDenied);
    }

    fn wire(frame: V6Reply) -> V6Reply {
        decode(&encode(&frame).unwrap()[4..]).unwrap()
    }

    #[test]
    fn real_v6_envelope_requires_bound_ticket_and_business_receipt() {
        let mut server = V6Server::default();
        let caps = CapabilitySet::BASIC_INPUT.union(CapabilitySet::MANAGE);
        let hello = wire(server.accept(V6_PROTOCOL_VERSION, 7, "lueying-settings.exe", caps));
        assert!(hello_ticket(hello.clone(), 8, caps).is_err());
        assert!(hello_ticket(hello.clone(), 7, CapabilitySet::PERSONAL_WRITE).is_err());
        assert_eq!(
            hello_ticket(V6Reply::rejected(0, V6Status::Denied), 7, caps)
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        let ticket = hello_ticket(hello, 7, caps).unwrap();
        let status = Reply {
            status: Some(EngineStatus {
                dict_source: "v1".into(),
                server_version: "0.1.0".into(),
                ..Default::default()
            }),
            ..denied()
        };
        let frame = wire(server.dispatch(&ticket, 1, V6Intent::Manage, &Request::Status, status));
        let reply = dispatched(frame.clone(), ticket).unwrap();
        assert!(checked(&Request::Status, reply).is_ok());
        let mut wrong = frame.clone();
        wrong.ticket.as_mut().unwrap().instance_gen += 1;
        assert!(dispatched(wrong, ticket).is_err());
        assert!(
            dispatched(
                V6Reply {
                    ticket: None,
                    ..frame.clone()
                },
                ticket
            )
            .is_err()
        );
        assert!(dispatched(V6Reply { seq: 2, ..frame }, ticket).is_err());
        for req in [Request::Status, Request::ReloadConfig, Request::FuzzyStats] {
            assert!(checked(&req, denied()).is_err());
            assert!(checked(&req, Reply::default()).is_err());
            assert_eq!(
                checked(&req, unsupported()).unwrap_err().kind(),
                ErrorKind::Unsupported
            );
        }
        let reload = |result| Reply {
            ext: Some(ExtReply::reload(result)),
            ..denied()
        };
        assert!(checked(&Request::ReloadConfig, reload(Ok(()))).is_ok());
        assert!(
            checked(&Request::ReloadConfig, reload(Err("配置损坏".into())))
                .unwrap_err()
                .to_string()
                .contains("配置损坏")
        );
        assert!(checked(&Request::ReloadConfig, success(json!({}))).is_err());
    }
}
