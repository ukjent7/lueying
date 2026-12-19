//! Opt-in, in-process replay adapter. No service registration or writer handle.
use lueying_core::{Engine, v1::*};
use lueying_protocol::{V6Ticket, WireWriteProof};

pub struct Mirror {
    published: V6Ticket,
    session: Session,
    events: Dispatcher,
}

impl Mirror {
    pub fn capture(
        enabled: bool,
        engine: &Engine,
        stamp: InputStamp,
        published: V6Ticket,
    ) -> Result<Option<Self>, Stale> {
        if !enabled {
            return Ok(None);
        }
        if published.connection_id != stamp.connection.0
            || published.instance_gen != stamp.instance.0
            || published.focus_epoch != stamp.focus.0
            || published.anchor_gen != stamp.anchor.0
        {
            return Err(Stale);
        }
        let page = shadow::capture(engine, stamp.clone()).map_err(|_| Stale)?;
        let mut session = Session::with_watermark(stamp, published.page_id)?;
        session.install(page)?;
        Ok(Some(Self {
            published,
            session,
            events: Dispatcher::default(),
        }))
    }

    pub fn ticket(&self, live: V6Ticket, index: usize) -> Result<PageTicket, Stale> {
        if self.published != live {
            return Err(Stale);
        }
        self.session.ticket(index).ok_or(Stale)
    }

    pub fn submit(&mut self, live: V6Ticket, event: Event) -> Result<RequestId, Stale> {
        if self.published != live {
            return Err(Stale);
        }
        self.events.enqueue(&self.session, event)
    }

    pub fn step(&mut self, live: V6Ticket) -> Option<Result<Effects, Stale>> {
        if self.published != live {
            self.events.discard();
            return Some(Err(Stale));
        }
        self.events.next(&mut self.session)
    }

    /// The legacy enum alone never attests document positions.
    pub fn finish(
        &mut self,
        live: V6Ticket,
        proof: WireWriteProof,
        ranges: Option<Receipt>,
        grant: Grant,
    ) -> Result<AppliedBatch, Recovery> {
        if live != self.published {
            self.events.discard();
            return verify(&mut self.session, HostResult::Unknown, grant);
        }
        let result = match proof {
            WireWriteProof::Applied => ranges.map_or(HostResult::Unproven, HostResult::Applied),
            WireWriteProof::AppliedPartial => HostResult::Partial,
            WireWriteProof::EndCompositionFailed => HostResult::EndFailed,
            WireWriteProof::Cancelled => HostResult::Cancelled,
            _ => HostResult::Unknown,
        };
        verify(&mut self.session, result, grant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn v1_shadow() {
        let (dict, _) = lueying_dict::Dictionary::from_text("你\t10000\tni\n");
        let mut engine = Engine::new(dict.into(), Default::default());
        for c in "ni".chars() {
            engine.process(lueying_core::Key::Letter(c));
        }
        let before = (engine.export_user(), engine.candidates(), engine.revision());
        let grant = Grant {
            select: true,
            learn: true,
            ..Default::default()
        };
        let stamp = InputStamp {
            raw: "ni".into(),
            cursor: 2,
            grant,
            ..Default::default()
        };
        let live = V6Ticket::default();
        assert!(
            Mirror::capture(false, &engine, stamp.clone(), live)
                .unwrap()
                .is_none()
        );
        for origin in [Origin::Keyboard, Origin::Mouse, Origin::Uia, Origin::Host] {
            let mut m = Mirror::capture(true, &engine, stamp.clone(), live)
                .unwrap()
                .unwrap();
            assert!(m.ticket(V6Ticket { page_id: 1, ..live }, 0).is_err());
            let intent = Intent::Select(m.ticket(live, 0).unwrap());
            m.submit(
                live,
                Event {
                    intent,
                    origin,
                    request: RequestId(0),
                    vk: 0,
                    scan: 0,
                    modifiers: 0,
                    repeat: 1,
                },
            )
            .unwrap();
            let Some(Ok(Effects::Write(batch))) = m.step(live) else {
                panic!()
            };
            assert_eq!(&*batch.outputs()[0], "你");
            let ranges = (origin != Origin::Mouse).then(|| batch.expected().clone());
            let live_ack = if origin == Origin::Uia {
                V6Ticket {
                    privacy_gen: 1,
                    ..live
                }
            } else {
                live
            };
            let proof = if origin == Origin::Host {
                WireWriteProof::AppliedPartial
            } else {
                WireWriteProof::Applied
            };
            assert_eq!(
                m.finish(live_ack, proof, ranges, grant).is_ok(),
                origin == Origin::Keyboard
            );
        }
        assert_eq!(
            before,
            (engine.export_user(), engine.candidates(), engine.revision())
        );
    }
}
