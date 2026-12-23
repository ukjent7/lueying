//! V1 sessions. Only range-capable hosts can confirm learning.
//! A failed selection requires a new host snapshot.
mod release;
pub use release::{Generation, Releases};
mod personal;
mod service;
use lueying_core::v1::brain_neural::NeuralBrain;
pub use service::{ReadingNavigation, Service};
enum Engine<'a> {
    Idle,
    Stat(CandidateEngine<'a, StatBrain<'a>>),
    Phrase(CandidateEngine<'a, brain_phrase::PhraseBrain<'a>>),
    Neural(CandidateEngine<'a, NeuralBrain<'a>>),
}
use crate::v1_profile::ProfileBridge;
use lueying_core::v1::calibration::sha;
use lueying_core::v1::{
    brain_stat::StatBrain,
    profile::{PrivacyState, ProfileScope},
    solver::CandidateEngine,
    *,
};

#[cfg(any(test, debug_assertions))]
#[derive(Copy, Clone)]
struct TestConfig {
    // Expected hashes come from the trusted host.
    base: Digest,
    language: Digest,
    readings: Digest,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    InvalidAssets,
    Resnapshot,
}
pub struct Composition<'a> {
    active: Option<Session>,
    engine: Engine<'a>,
    // Drop the borrowed engine before releasing its storage.
    lease: Option<std::sync::Arc<Generation<'static>>>,
    dispatch: Dispatcher,
    assets: Assets,
    privacy: PrivacyState,
}
#[cfg(any(test, debug_assertions))]
impl TestConfig {
    pub fn begin<'a>(
        self,
        base: &'a [u8],
        language: &'a [u8],
        mut stamp: InputStamp,
        privacy: PrivacyState,
        watermark: u64,
    ) -> Result<Composition<'a>, Stop> {
        let Self {
            base: b,
            language: l,
            readings,
        } = self;
        if sha(base) != b || sha(language) != l || !stamp.grant.select {
            return Err(Stop::InvalidAssets);
        }
        let (lex, brain) =
            brain_stat::paired(base, language, readings).map_err(|_| Stop::InvalidAssets)?;
        if brain
            .lm
            .as_ref()
            .is_none_or(|lm| lm.components().iter().any(|b| !b.is_empty()))
        {
            return Err(Stop::InvalidAssets);
        }
        stamp.assets = b;
        stamp.brain = l;
        if privacy.is_restricted() {
            stamp.grant.context = false;
            stamp.grant.personal = false;
            stamp.grant.learn = false;
            stamp.grant.extensions = false;
            stamp.context = [0; 32];
        }
        let assets = Assets {
            digest: b,
            brain: brain.contract(),
        };
        Ok(Composition {
            lease: None,
            active: Some(
                Session::with_watermark(stamp, watermark).map_err(|_| Stop::InvalidAssets)?,
            ),
            engine: Engine::Stat(CandidateEngine::new(lex, brain, Default::default())),
            dispatch: Default::default(),
            assets,
            privacy,
        })
    }
}
impl Composition<'_> {
    pub fn stamp(&self) -> Option<&InputStamp> {
        self.active.as_ref().map(Session::stamp)
    }
    pub fn ticket(&self, i: usize) -> Option<PageTicket> {
        self.active.as_ref()?.ticket(i)
    }
    /// Drop the pending batch and draft before requesting a new host snapshot.
    pub fn abort(&mut self, bridge: &mut ProfileBridge) -> Stop {
        self.active = None;
        self.dispatch.discard();
        match &self.engine {
            Engine::Idle => unreachable!(),
            Engine::Stat(e) => e.clear(),
            Engine::Neural(e) => e.clear(),
            Engine::Phrase(e) => e.clear(),
        }
        bridge.disable_exposure();
        Stop::Resnapshot
    }
    fn guard(&mut self, live: &InputStamp, bridge: &mut ProfileBridge) -> Result<(), Stop> {
        if self.stamp() != Some(live)
            || live.grant.epoch < bridge.writer().permission_epoch()
            || live.scope != bridge.writer().bound_scope().to_v1_scope()
            || live.profile_revision != bridge.revision()
            || live.deletion != bridge.durable_deletion_watermark()
            || live.profile != bridge.writer().profile_id()
            || live.raw.len() > 80
            || !live.raw.is_ascii()
        {
            return Err(self.abort(bridge));
        }
        Ok(())
    }
    pub fn page(
        &mut self,
        live: &InputStamp,
        bridge: &mut ProfileBridge,
        left: &str,
        now: u64,
    ) -> Result<FrozenPage, Stop> {
        self.guard(live, bridge)?;
        let view = bridge.project(
            ProfileScope::from_v1_scope(live.scope),
            live.grant,
            self.privacy,
        );
        let q = Query {
            raw: &live.raw,
            cursor: RawPos::new(&live.raw, live.cursor).ok_or(Stop::Resnapshot)?,
            goal: live.goal.clone(),
            scheme: live.scheme,
            context: AuthorizedContext {
                left: if live.grant.context { left } else { "" },
                right: "",
            },
            options: &Options {
                digest: live.options,
            },
            grant: live.grant,
            assets: &self.assets,
            profile: view.contract_view(),
            stamp: live.clone(),
        };
        // CandidateEngine dispatches Goal::Readings to its installed ReadingIndex.
        let page = match &self.engine {
            Engine::Idle => unreachable!(),
            Engine::Stat(e) => e.solve_snapshot(q, &view, now),
            Engine::Neural(e) => e.solve_snapshot(q, &view, now),
            Engine::Phrase(e) => e.solve_snapshot(q, &view, now),
        };
        if self.active.as_mut().unwrap().install(page.clone()).is_err() {
            return Err(self.abort(bridge));
        }
        Ok(page)
    }
    pub fn event(
        &mut self,
        live: &InputStamp,
        bridge: &mut ProfileBridge,
        event: Event,
    ) -> Result<Effects, Stop> {
        self.guard(live, bridge)?;
        let s = self.active.as_mut().unwrap();
        if self.dispatch.enqueue(s, event).is_ok()
            && let Some(Ok(e)) = self.dispatch.next(s)
        {
            return Ok(e);
        }
        Err(self.abort(bridge))
    }
    pub fn acknowledge(
        &mut self,
        live: &InputStamp,
        bridge: &mut ProfileBridge,
        proof: HostResult,
    ) -> Result<AppliedBatch, Stop> {
        self.guard(live, bridge)?;
        verify(self.active.as_mut().unwrap(), proof, live.grant).map_err(|_| self.abort(bridge))
    }
}
/// Isolated service test host. A host without range receipts can inspect the
/// candidate window, but gets no write or learning capability. Input is a
/// single ASCII composition on stdin. The asset pins come from the launcher.
#[cfg(any(test, debug_assertions))]
pub fn test_host(args: &[String]) -> Result<(), Stop> {
    let [dir, base_hash, language_hash, readings_hash] = args else {
        return Err(Stop::InvalidAssets);
    };
    fn digest(s: &str) -> Result<Digest, Stop> {
        if s.len() != 64 || !s.is_ascii() {
            return Err(Stop::InvalidAssets);
        }
        let mut d = [0; 32];
        for (i, x) in d.iter_mut().enumerate() {
            *x = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| Stop::InvalidAssets)?
        }
        Ok(d)
    }
    let config = TestConfig {
        base: digest(base_hash)?,
        language: digest(language_hash)?,
        readings: digest(readings_hash)?,
    };
    let read = |name: &str| {
        std::fs::read(std::path::Path::new(dir).join(name)).map_err(|_| Stop::InvalidAssets)
    };
    let base = read("base.lyb")?;
    let lm = read("language.lym")?;
    let stamp = InputStamp {
        grant: Grant {
            select: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bridge = ProfileBridge::new(&stamp);
    let mut c = config.begin(&base, &lm, stamp, PrivacyState::Unknown, 0)?;
    use std::io::Read;
    let mut raw = String::new();
    std::io::stdin()
        .take(83)
        .read_to_string(&mut raw)
        .map_err(|_| Stop::Resnapshot)?;
    let raw = raw.trim_end_matches(['\r', '\n']);
    if raw.is_empty() || raw.len() > 80 || !raw.is_ascii() {
        return Err(Stop::Resnapshot);
    }
    for ch in raw.chars() {
        let live = c.stamp().ok_or(Stop::Resnapshot)?.clone();
        c.event(
            &live,
            &mut bridge,
            Event {
                request: RequestId(0),
                vk: 0,
                scan: 0,
                repeat: 1,
                modifiers: 0,
                origin: Origin::Keyboard,
                intent: Intent::Type(ch),
            },
        )?;
    }
    let live = c.stamp().ok_or(Stop::Resnapshot)?.clone();
    let page = c.page(&live, &mut bridge, "", 0)?;
    let window: Vec<_> = page
        .first_window()
        .iter()
        .map(|a| a.display.as_ref())
        .collect();
    println!("{}", serde_json::json!(window));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corrupt_assets_are_rejected() {
        let stamp = InputStamp {
            grant: Grant {
                select: true,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            (TestConfig {
                base: [0; 32],
                language: [0; 32],
                readings: [0; 32]
            })
            .begin(&[], &[], stamp, PrivacyState::Normal, 0),
            Err(Stop::InvalidAssets)
        ));
    }
    #[test]
    #[ignore = "stage5 installed service replay"]
    fn v1_windows_e2e() {
        let d = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
        let b = std::fs::read(d.join("base.lyb")).unwrap();
        let l = std::fs::read(d.join("language.lym")).unwrap();
        let opt = TestConfig {
            base: sha(&b),
            language: sha(&l),
            readings: [0; 32],
        };
        for case in 0..5 {
            let raw = if case == 4 { "ni'hao" } else { "nihao" };
            let mut stamp = InputStamp {
                raw: raw.into(),
                cursor: raw.len(),
                grant: Grant {
                    select: true,
                    personal: true,
                    context: true,
                    ..Default::default()
                },
                ..Default::default()
            };
            if case == 4 {
                stamp.goal = Goal::Readings {
                    span: RawRange::new(raw, 0, raw.len()).unwrap(),
                    split: SplitConstraint::Any,
                    after: None,
                }
            }
            let mut bridge = ProfileBridge::new(&stamp);
            if matches!(case, 0 | 3) {
                let manual = format!(
                    "{}\np\tni'hao\t你的置顶\n",
                    crate::v1_profile::EXPLICIT_TSV_HEADER
                );
                bridge.import_manual(&manual).unwrap();
                stamp.profile_revision = bridge.revision();
                stamp.deletion = bridge.durable_deletion_watermark();
            }
            let before = bridge.storage_probes();
            let privacy = if case == 3 {
                PrivacyState::Private
            } else {
                PrivacyState::Normal
            };
            let mut c = opt.begin(&b, &l, stamp, privacy, 12).unwrap();
            let live = c.stamp().unwrap().clone();
            let page = c.page(&live, &mut bridge, "", 0).unwrap();
            assert!(!page.first_window().is_empty());
            assert_eq!(
                bridge.storage_probes() - before,
                if case == 3 { 0 } else { 1 }
            );
            assert_eq!(
                page.first_window()[0].display.as_ref() == "你的置顶",
                case == 0
            );
            let t = c.ticket(0).unwrap();
            let event = Event {
                request: RequestId(0),
                vk: 49,
                scan: 0,
                modifiers: 0,
                repeat: 1,
                origin: Origin::Keyboard,
                intent: Intent::Select(t),
            };
            if case == 1 {
                c.page(&live, &mut bridge, "", 0).unwrap();
                assert_eq!(c.event(&live, &mut bridge, event), Err(Stop::Resnapshot));
                assert!(c.ticket(0).is_none());
                continue;
            }
            let Effects::Write(batch) = c.event(&live, &mut bridge, event).unwrap() else {
                panic!()
            };
            assert_eq!(batch.outputs()[0], page.first_window()[0].display);
            let live = c.stamp().unwrap().clone();
            if case == 2 {
                assert!(
                    c.acknowledge(&live, &mut bridge, HostResult::Partial)
                        .is_err()
                );
                assert!(c.stamp().is_none());
                assert!(!bridge.personal_exposure_allowed());
            } else {
                c.acknowledge(
                    &live,
                    &mut bridge,
                    HostResult::Applied(batch.expected().clone()),
                )
                .unwrap();
            }
        }
    }
}
