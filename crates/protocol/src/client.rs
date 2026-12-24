//! Blocking v6 transport for tools. TSF shares the receipt checks with overlapped I/O.
use super::{CapabilitySet, Reply, Request, V6Intent, V6Reply, V6Request, V6Status, V6Ticket};
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};

pub fn open_pipe(name: &str) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Same rights as TSF: exclude FILE_CREATE_PIPE_INSTANCE; identification only.
        options
            .access_mode(0x0012_019B)
            .share_mode(0)
            .security_qos_flags(0x0001_0000);
    }
    options.open(name)
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

pub fn checked(
    frame: V6Reply,
    session: u64,
    requested: CapabilitySet,
    previous: Option<V6Ticket>,
) -> io::Result<(V6Ticket, Reply)> {
    let seq = match previous {
        Some(t) => t
            .request_seq
            .checked_add(1)
            .ok_or_else(|| invalid("v6 序号耗尽"))?,
        None => 0,
    };
    if frame.seq != seq {
        return Err(invalid("v6 回执序号不符"));
    }
    match frame.effective_status() {
        V6Status::Denied => {
            return Err(io::Error::new(ErrorKind::PermissionDenied, "v6 请求被拒绝"));
        }
        V6Status::Accepted => {}
        status => return Err(invalid(&format!("v6 结果未确认: {status:?}"))),
    }
    let (Some(t), Some(reply)) = (frame.ticket, frame.reply) else {
        return Err(invalid("v6 回执不完整"));
    };
    if t.request_seq != seq
        || t.session_id != session
        || t.connection_id == 0
        || !requested.contains(t.capability_mask)
        || !t.allows(CapabilitySet::BASIC_INPUT)
        || previous.is_some_and(|p| {
            p.connection_id != t.connection_id
                || p.instance_gen != t.instance_gen
                || p.session_id != t.session_id
                || p.capability_mask != t.capability_mask
        })
    {
        return Err(invalid("v6 回执票据与会话不符"));
    }
    Ok((t, reply))
}

fn transact(pipe: &mut (impl Read + Write), req: V6Request) -> io::Result<V6Reply> {
    let frame = super::encode(&req).map_err(|e| invalid(&e.to_string()))?;
    pipe.write_all(&frame)?;
    pipe.flush()?;
    let body = super::read_frame(pipe).map_err(|e| invalid(&e.to_string()))?;
    super::decode(&body).map_err(|e| invalid(&e.to_string()))
}

pub struct Client<T> {
    pipe: T,
    ticket: Option<V6Ticket>,
}

impl<T: Read + Write> Client<T> {
    pub fn hello(mut pipe: T, host: &str, requested: CapabilitySet) -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let session =
            (u64::from(std::process::id()) << 32) | u64::from(NEXT.fetch_add(1, Ordering::Relaxed));
        let frame = transact(&mut pipe, V6Request::hello(session, host, requested))?;
        let (ticket, _) = checked(frame, session, requested, None)?;
        Ok(Self {
            pipe,
            ticket: Some(ticket),
        })
    }

    pub fn ticket(&self) -> io::Result<V6Ticket> {
        self.ticket.ok_or_else(|| invalid("v6 连接已失效"))
    }

    pub fn dispatch(&mut self, body: Request) -> io::Result<Reply> {
        let t = self.ticket()?;
        let intent = V6Intent::classify(&body).map_err(|_| invalid("非法 v6 意图"))?;
        if !t.allows(body.required_capabilities())
            || (intent == V6Intent::Manage && !t.allows(CapabilitySet::MANAGE))
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "未取得所需权限，请核对工具安装目录与登录身份",
            ));
        }
        if intent == V6Intent::Commit || body.session_id().is_some_and(|id| id != t.session_id) {
            return Err(invalid("非法 v6 请求或会话"));
        }
        let next = t
            .request_seq
            .checked_add(1)
            .ok_or_else(|| invalid("v6 序号耗尽"))?;
        // An uncertain write or invalid response invalidates this stream permanently.
        self.ticket = None;
        let frame = transact(&mut self.pipe, V6Request::dispatch(t, next, intent, body))?;
        let (ticket, reply) = checked(frame, t.session_id, t.capability_mask, Some(t))?;
        self.ticket = Some(ticket);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Privilege, V6_PROTOCOL_VERSION, V6Server};
    const BASIC: CapabilitySet = CapabilitySet::BASIC_INPUT;

    #[cfg(unix)]
    #[test]
    fn real_frames_chain_and_fail_closed_on_downgrade_or_eof() {
        use std::os::unix::net::UnixStream;
        use std::time::Duration;
        let (pipe, mut peer) = UnixStream::pair().unwrap();
        let timeout = Some(Duration::from_secs(3));
        pipe.set_read_timeout(timeout).unwrap();
        peer.set_read_timeout(timeout).unwrap();
        let worker = std::thread::spawn(move || {
            let mut server = V6Server::default();
            for seq in 0..=3 {
                let body = crate::read_frame(&mut peer).unwrap();
                let req = crate::decode::<V6Request>(&body).unwrap();
                if seq == 0 {
                    let V6Request::Hello { session, host, .. } = req else {
                        panic!("missing hello")
                    };
                    let frame = server.accept(V6_PROTOCOL_VERSION, session, &host, BASIC);
                    peer.write_all(&crate::encode(&frame).unwrap()).unwrap();
                    continue;
                }
                assert!(
                    matches!(req,V6Request::Dispatch {next_seq,body:Request::Sync{..},..} if next_seq == seq)
                );
                if seq == 3 {
                    break;
                }
                let reply = server.handle(V6_PROTOCOL_VERSION, &req, Reply::default());
                peer.write_all(&crate::encode(&reply).unwrap()).unwrap();
            }
        });
        let mut client = Client::hello(pipe, "test", BASIC.union(CapabilitySet::MANAGE)).unwrap();
        let session = client.ticket().unwrap().session_id;
        for req in [Request::Shutdown, Request::Status] {
            assert_eq!(
                client.dispatch(req).unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        }
        for seq in 1..=2 {
            client.dispatch(Request::Sync { session }).unwrap();
            assert_eq!(client.ticket().unwrap().request_seq, seq);
        }
        assert!(client.dispatch(Request::Sync { session }).is_err());
        assert!(client.ticket().is_err());
        worker.join().unwrap();
    }

    #[test]
    fn host_can_toggle_punct_with_basic_ticket() {
        let req = Request::TogglePunct;
        assert_eq!(req.privilege(), Privilege::Host);
        assert_eq!(req.required_capabilities(), BASIC);
        assert_eq!(V6Intent::classify(&req), Ok(V6Intent::Control));
        let mut server = V6Server::default();
        let t = server
            .accept(V6_PROTOCOL_VERSION, 7, "host", BASIC)
            .ticket
            .unwrap();
        let frame = server.dispatch(&t, 1, V6Intent::Control, &req, Reply::default());
        assert!(checked(frame, 7, BASIC, Some(t)).is_ok());
        assert!(!t.allows(Request::ReloadConfig.required_capabilities()));
    }

    #[test]
    fn second_pipe_uses_global_incarnation_for_commit_batch() {
        for instance in [1, 42] {
            let mut server = V6Server::default();
            let t = server
                .accept_instance(V6_PROTOCOL_VERSION, 7, "host", BASIC, instance)
                .ticket
                .unwrap();
            assert_eq!(t.instance_gen, instance);
            let req = Request::Sync { session: 7 };
            let reply = Reply {
                commit_batch: Some(crate::CommitBatchMeta {
                    session: 7,
                    incarnation: instance,
                    focus_epoch: 0,
                    batch_id: 1,
                }),
                commit_parts: vec![crate::CommitPart::new((instance, 1).into(), "字", 0)],
                ..Default::default()
            };
            let frame = server.dispatch(&t, 1, V6Intent::Sync, &req, reply);
            assert!(checked(frame, 7, BASIC, Some(t)).is_ok());
            assert_eq!(
                server
                    .accept_instance(V6_PROTOCOL_VERSION, 7, "host", BASIC, instance)
                    .status,
                V6Status::Denied
            );
        }
    }

    #[test]
    fn rejects_cross_session_replay_and_capability_changes() {
        let t = V6Ticket::issue(2, 7, 4, BASIC);
        let accepted = |t: V6Ticket| V6Reply::accepted(t.request_seq, t, Reply::default(), vec![]);
        assert!(checked(accepted(t), 8, BASIC, None).is_err());
        assert!(checked(accepted(t), 7, BASIC, Some(t)).is_err());
        for bad in [
            V6Ticket {
                connection_id: 3,
                ..t
            },
            V6Ticket {
                instance_gen: 9,
                ..t
            },
            V6Ticket {
                capability_mask: BASIC.union(CapabilitySet::PERSONAL_READ),
                ..t
            },
        ] {
            assert!(
                checked(
                    accepted(V6Ticket {
                        request_seq: 1,
                        ..bad
                    }),
                    7,
                    BASIC,
                    Some(t)
                )
                .is_err()
            );
        }
        assert_eq!(
            checked(V6Reply::rejected(1, V6Status::Denied), 7, BASIC, Some(t))
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
    }
}
