use super::*;
use lueying_protocol::{
    ContextPayload, ContextText, Reply, Request, WirePrivacyState as Privacy, v1::Operation,
};
use lueying_server::{active_session::ActiveSession, shuangpin::SchemeId, v1_switch::Service};
use std::sync::Arc;

struct Host {
    service: Service,
    id: u64,
    sequence: u64,
    grant: Grant,
}

impl Host {
    fn new(g: &Arc<Releases>, id: u64, i: &Initial) -> Self {
        let mut service = Service::new(g, id, id, id);
        service.scheme(
            [
                SchemeId::Full,
                SchemeId::Mspy,
                SchemeId::Sogou,
                SchemeId::Xiaohe,
                SchemeId::Ziranma,
            ][i.scheme as usize],
        );
        service.output_mode(false, true, true, "process_replay");
        let mut h = Self {
            service,
            id,
            sequence: 0,
            grant: i.access(),
        };
        h.context(&i.left, &i.right, Privacy::Normal);
        h
    }
    fn send(&mut self, request: Request) -> Reply {
        self.service.handle(&request, self.grant)
    }
    fn context(&mut self, left: &str, right: &str, privacy: Privacy) -> Reply {
        self.sequence += 1;
        self.send(Request::Context {
            session: self.id,
            payload: ContextPayload {
                epoch: 1,
                sequence: self.sequence,
                anchor_revision: self.sequence,
                privacy,
                left: ContextText::Known(left.into()),
                right: ContextText::Known(right.into()),
                ..Default::default()
            },
        })
    }
    fn key(&self, key: K, test: bool) -> Request {
        Request::V1 {
            session: self.id,
            op: Operation::Key {
                sequence: self.sequence,
                test,
                key,
                vk: 0,
                scan: 0,
                modifiers: 0,
                repeat: 0,
            },
        }
    }
    fn press(&mut self, key: K, t: &mut Trace) -> Reply {
        self.sequence += 1;
        let revision = self.service.publication_revision();
        let preview = self.send(self.key(key, true));
        t.check(
            preview.publication_revision == revision && preview.commits.is_empty(),
            "preview mutated publication",
        );
        self.send(self.key(key, false))
    }
    fn pick(&mut self, slot: usize, publication_revision: u64) -> Reply {
        self.send(Request::PickAt {
            session: self.id,
            slot,
            publication_revision,
        })
    }
    fn scan(&mut self, mut r: Reply, target: &str, t: &mut Trace) {
        let mut seen = BTreeSet::new();
        let mut pages = 0;
        let mut hit = None;
        let raw = r.preedit.clone();
        while let Some(nav) = self.service.reading_navigation() {
            pages += 1;
            t.check(
                nav.page == pages && r.preedit == raw && r.commits.is_empty(),
                "unexpected reading navigation",
            );
            for item in &r.candidates {
                if item == target {
                    hit = Some(pages)
                }
                t.check(seen.insert(item.clone()), "duplicate reading");
            }
            if !nav.next {
                break;
            }
            if pages >= 10000 {
                t.check(false, "reading scan did not terminate");
                break;
            }
            let previous = r;
            r = self.press(K::PageDown, t);
            t.check(
                previous.publication_revision != r.publication_revision,
                "publication unchanged",
            );
            let stale = self.pick(0, previous.publication_revision);
            t.check(
                stale.commits.is_empty()
                    && stale.candidates == r.candidates
                    && stale.preedit == raw,
                "stale pick changed view",
            );
            if pages == 1 {
                let back = self.press(K::PageUp, t);
                t.check(
                    back.candidates == previous.candidates
                        && back.preedit == raw
                        && back.commits.is_empty()
                        && self.service.reading_navigation() == Some(nav),
                    "reading round trip",
                );
                let again = self.press(K::PageDown, t);
                t.check(again.candidates == r.candidates, "reading replay");
                r = again;
            }
        }
        t.probes
            .push(json!({"pages":pages,"unique":seen.len(),"target":target,"found_page":hit}));
        t.check(hit.is_some(), "unreachable reading");
    }
}

pub(super) fn run(g: &Arc<Releases>, c: &Case, t: &mut Trace) -> Result<()> {
    let active = ActiveSession::new();
    active.activate(1);
    let mut selected = None;
    let mut epochs = BTreeMap::new();
    let mut hosts = BTreeMap::from([(1, Host::new(g, 1, &c.initial))]);
    for step in &c.steps {
        let id = active.get();
        let current = hosts.get_mut(&id);
        let r = match step {
            Step::Focus { session, focused } => {
                let changed = if *focused {
                    active.activate(*session)
                } else {
                    active.blur(*session)
                };
                t.check(
                    changed
                        == if *focused {
                            id != *session
                        } else {
                            id == *session
                        },
                    "active session CAS",
                );
                let host = hosts
                    .entry(*session)
                    .or_insert_with(|| Host::new(g, *session, &c.initial));
                let probe = c.tagged("focus_draft") && *focused;
                if probe {
                    host.sequence += 1;
                    host.send(host.key(K::Space, true));
                }
                let reply = host.send(Request::Focus {
                    session: *session,
                    focused: *focused,
                });
                if probe {
                    let stale = host.send(host.key(K::Space, false));
                    t.check(
                        stale.commits.is_empty() && stale.preedit.is_empty(),
                        "stale draft after focus",
                    );
                }
                if !focused && id != *session && id != 0 {
                    t.check(active.get() == id, "late blur cleared active session");
                    hosts
                        .get_mut(&id)
                        .unwrap()
                        .send(Request::Sync { session: id })
                } else {
                    reply
                }
            }
            Step::Context {
                left,
                right,
                privacy,
            } => {
                let h = current.ok_or("context without focus")?;
                let mode = match privacy.as_str() {
                    "normal" => Privacy::Normal,
                    "private" => Privacy::Private,
                    _ => Privacy::Unknown,
                };
                if c.tagged("revoke") {
                    let revision = h.service.publication_revision();
                    h.sequence += 1;
                    h.send(h.key(K::Space, true));
                    h.grant.context = false;
                    let r = h.context(left, right, mode);
                    let stale = h.send(h.key(K::Space, false));
                    let pick = h.pick(0, revision);
                    t.check(
                        stale.commits.is_empty() && pick.commits.is_empty() && h.service.private(),
                        "revocation left selectable draft",
                    );
                    r
                } else {
                    h.context(left, right, mode)
                }
            }
            Step::Pick { index } => {
                let h = current.ok_or("pick without focus")?;
                h.pick(*index, h.service.publication_revision())
            }
            _ => {
                let h = current.ok_or("key without focus")?;
                let mut r = Reply::default();
                let mut commits = vec![];
                for k in step.keys()? {
                    r = h.press(k, t);
                    commits.append(&mut r.commits);
                }
                r.commits = commits;
                r
            }
        };
        if let Some(meta) = &r.commit_batch
            && let Some(previous) = epochs.insert(id, meta.focus_epoch)
            && c.tagged("focus_epoch")
        {
            t.check(
                meta.focus_epoch == previous + 1,
                "focus epoch did not advance once",
            );
        }
        let h = hosts.get_mut(&active.get());
        let nav = h.as_ref().and_then(|h| h.service.reading_navigation());
        if let Some(h) = h {
            if c.tagged("revoke") && matches!(step, Step::Type { .. }) {
                t.check(
                    !h.service.private() && !r.candidates.is_empty(),
                    "missing authorized precondition",
                )
            }
            if !h.grant.context {
                t.check(h.service.private(), "unauthorized context enabled")
            }
            for tag in &c.tags {
                if let Some(word) = tag.strip_prefix("reachable=")
                    && t.frames.len() + 1 == c.steps.len()
                {
                    h.scan(r.clone(), word, t);
                }
                if let Some(word) = tag.strip_prefix("first=")
                    && matches!(step, Step::Type { .. })
                {
                    t.check(
                        r.candidates.first().is_some_and(|s| s == word),
                        "wrong first candidate",
                    )
                }
            }
        }
        // Reply.highlight is local to the visible window. Only compare it on
        // return to the original window. Session checks the absolute index.
        if c.tagged("selection_roundtrip")
            && let Step::Key { key, .. } = step
        {
            match key.as_str() {
                "down" => selected = Some((r.highlight, r.candidates.clone())),
                "page_down" => t.check(
                    selected.as_ref().is_some_and(|(_, w)| w != &r.candidates),
                    "no page change",
                ),
                "page_up" => t.check(
                    selected.as_ref() == Some(&(r.highlight, r.candidates.clone())),
                    "highlight not restored",
                ),
                _ => {}
            }
        }
        t.frames.push(json!({
            "raw": r.preedit,
            "cursor": null,
            "commits": r.commits,
            "passthrough": r.passthrough,
            "goal": if nav.is_some() {"readings"} else {"compose"},
            "window": r.candidates,
            "highlight": null,
            "page": nav.map(|n| json!({"index":n.page-1,"items":r.candidates})),
        }));
    }
    Ok(())
}
