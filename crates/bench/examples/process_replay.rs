//! Deterministic V1 process checks. No host ACK, timing or rendering assertions.
#[path = "process_replay/server.rs"]
mod server;
#[path = "process_replay/session.rs"]
mod session;

use lueying_core::v1::{
    Grant,
    calibration::sha,
    generation::{LoadedBrain, Manifest, hex},
};
use lueying_protocol::KeyMsg as K;
use lueying_server::v1_switch::Releases;
use serde::Deserialize;
use serde_json::{Value as V, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::Path,
    process::{Command, ExitCode},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Layer {
    CoreSession,
    ServerPaired,
    WinKeys,
    Tsf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    select: bool,
    learn: bool,
    context: bool,
    #[serde(default)]
    personal: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Initial {
    raw: String,
    cursor: usize,
    goal: String,
    scheme: u64,
    grant: Access,
    left: String,
    right: String,
    #[serde(default)]
    pin: Option<[String; 2]>,
}
impl Initial {
    fn access(&self) -> Grant {
        Grant {
            select: self.grant.select,
            learn: self.grant.learn,
            context: self.grant.context,
            personal: self.grant.personal,
            ..Default::default()
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Type {
        text: String,
    },
    Key {
        key: String,
        value: Option<V>,
    },
    Focus {
        focused: bool,
        session: u64,
    },
    Context {
        left: String,
        right: String,
        privacy: String,
    },
    Pick {
        index: usize,
    },
}

impl Step {
    fn keys(&self) -> Result<Vec<K>> {
        match self {
            Self::Type { text }
                if !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(text
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphabetic() {
                            K::Letter(c)
                        } else {
                            K::Punct(c)
                        }
                    })
                    .collect())
            }
            Self::Key { key, value } => {
                let arg = value.as_ref().unwrap_or(&V::Null);
                Ok(vec![match key.as_str() {
                    "letter" | "punct" => {
                        let c: char = serde_json::from_value(arg.clone())?;
                        if key == "letter" && c.is_ascii_alphabetic() {
                            K::Letter(c)
                        } else if key == "punct" && c.is_ascii_punctuation() {
                            K::Punct(c)
                        } else {
                            return Err("invalid character".into());
                        }
                    }
                    "digit" if arg.as_u64().is_some_and(|d| d <= 9) => {
                        K::Digit(serde_json::from_value(arg.clone())?)
                    }
                    _ if value.is_some() => return Err("unexpected key value".into()),
                    "space" => K::Space,
                    "enter" => K::Enter,
                    "esc" => K::Esc,
                    "backspace" => K::Backspace,
                    "delete" => K::Delete,
                    "segment_backspace" => K::SegmentBackspace,
                    "segment_delete" => K::SegmentDelete,
                    "left" => K::Left,
                    "right" => K::Right,
                    "segment_left" => K::SegmentLeft,
                    "segment_right" => K::SegmentRight,
                    "up" => K::Up,
                    "down" => K::Down,
                    "home" => K::Home,
                    "end" => K::End,
                    "page_up" => K::PageUp,
                    "page_down" => K::PageDown,
                    "tab" => K::Tab,
                    "shift" => K::Shift,
                    _ => return Err(format!("unknown key {key}").into()),
                }])
            }
            _ => Err("invalid typing step".into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    schema_version: String,
    case_id: String,
    layer: Layer,
    tags: Vec<String>,
    suite_ref: V,
    initial: Initial,
    steps: Vec<Step>,
    expect: Vec<V>,
}
impl Case {
    fn tagged(&self, name: &str) -> bool {
        self.tags.iter().any(|t| t == name)
    }
    fn validate(&self) -> Result<()> {
        let i = &self.initial;
        if self.schema_version != "process-replay-v1"
            || self.case_id.trim().is_empty()
            || self.case_id.contains(['\t', '\n', '\r'])
            || !self.suite_ref.is_null()
            || self.steps.is_empty()
            || self.steps.len() != self.expect.len()
            || i.goal != "compose"
            || i.scheme > 4
            || !i.raw.is_ascii()
            || i.cursor > i.raw.len()
            || i.raw.len() > 80
            || (self.layer != Layer::CoreSession && (!i.raw.is_empty() || i.pin.is_some()))
            || (i.pin.is_some() && !i.grant.personal)
        {
            return Err("invalid L1 case or unsupported initial state".into());
        }
        if self.tags.iter().any(|tag| tag.starts_with("reachable="))
            && (self.layer != Layer::ServerPaired
                || !matches!(self.steps.last(), Some(Step::Key{key,..}) if key=="tab"))
        {
            return Err("reading scan requires terminal server Tab".into());
        }
        for (step, frame) in self.steps.iter().zip(&self.expect) {
            match step {
                Step::Key { .. } | Step::Type { .. } => {
                    let keys = step.keys()?;
                    if self.layer == Layer::WinKeys
                        && (!self.tagged("ctrl") || !matches!(&keys[..], [K::Letter(_)]))
                    {
                        return Err("win-keys expects a Ctrl letter".into());
                    }
                }
                Step::Pick { .. }
                    if matches!(self.layer, Layer::ServerPaired | Layer::CoreSession) => {}
                Step::Focus { session, .. }
                    if self.layer == Layer::ServerPaired && *session > 0 => {}
                Step::Context { privacy, .. }
                    if self.layer == Layer::ServerPaired
                        && matches!(privacy.as_str(), "normal" | "private" | "unknown") => {}
                _ => return Err("op not supported by layer".into()),
            }
            let obj = frame.as_object().ok_or("expected frame")?;
            let fields = [
                "raw",
                "cursor",
                "commits",
                "passthrough",
                "goal",
                "window",
                "highlight",
                "page",
            ];
            if obj.len() != fields.len()
                || !fields.iter().all(|f| obj.contains_key(*f))
                || obj.values().all(V::is_null)
            {
                return Err(
                    "expected eight explicit frame fields and at least one assertion".into(),
                );
            }
            for (name, v) in obj {
                if v.is_null() {
                    continue;
                }
                let valid = match name.as_str() {
                    "raw" => v.is_string(),
                    "goal" => matches!(v.as_str(), Some("compose" | "readings")),
                    "cursor" | "highlight" => v.is_u64(),
                    "passthrough" => v.is_boolean(),
                    "window" | "commits" => strings(v),
                    "page" => {
                        v.as_object().is_some_and(|p| p.len() == 2)
                            && v["index"].is_u64()
                            && strings(&v["items"])
                    }
                    _ => false,
                };
                if !valid {
                    return Err(format!("bad frame field {name}").into());
                }
            }
        }
        Ok(())
    }
}
fn strings(v: &V) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(V::is_string))
}

#[derive(Default)]
struct Trace {
    frames: Vec<V>,
    errors: Vec<String>,
    probes: Vec<V>,
}
impl Trace {
    fn check(&mut self, ok: bool, what: &str) {
        if !ok {
            self.errors
                .push(format!("step {}: {what}", self.frames.len() + 1))
        }
    }
    fn compare(&mut self, c: &Case) {
        for (n, (want, got)) in c.expect.iter().zip(&self.frames).enumerate() {
            for (k, v) in want.as_object().unwrap() {
                if !v.is_null() && got[k] != *v {
                    self.errors
                        .push(format!("step {}: {k} expected {v}, got {}", n + 1, got[k]))
                }
            }
        }
    }
}

fn main() -> Result<ExitCode> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let opts = args
        .as_chunks::<2>()
        .0
        .iter()
        .map(|a| (a[0].as_str(), Path::new(&a[1])))
        .collect::<BTreeMap<_, _>>();
    if args.len() != 8
        || opts.keys().copied().collect::<Vec<_>>()
            != ["--assets", "--cases", "--mismatch", "--out"]
    {
        return Err("expected --cases FILE --assets DIR --out FILE --mismatch FILE".into());
    }
    if opts["--out"] == opts["--mismatch"]
        || [opts["--out"], opts["--mismatch"]].contains(&opts["--cases"])
    {
        return Err("reports and cases must use separate paths".into());
    }
    let dir = opts["--assets"].canonicalize()?;
    let root = dir.parent().ok_or("missing generation root")?;
    // Configure the real server loader before process start, without mutating shared environment.
    if env::var_os("LUEYING_V1_RELEASE").as_deref() != Some(root.as_os_str())
        || env::var("LUEYING_V1_ALLOW_CANDIDATE").as_deref() != Ok("1")
        || env::var("LUEYING_V1_PROFILE").as_deref() != Ok("volatile")
    {
        let status = Command::new(env::current_exe()?)
            .args(args)
            .env("LUEYING_V1_RELEASE", root)
            .env("LUEYING_V1_ALLOW_CANDIDATE", "1")
            .env("LUEYING_V1_PROFILE", "volatile")
            .status()?;
        return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
    }
    let data = fs::read_to_string(opts["--cases"])?;
    let mut cases = vec![];
    let mut seen = BTreeSet::new();
    for (n, line) in data.lines().enumerate() {
        let c: Case = serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1))?;
        c.validate().map_err(|e| format!("{}: {e}", c.case_id))?;
        if !seen.insert(c.case_id.clone()) {
            return Err("duplicate case".into());
        }
        cases.push(c);
    }
    if cases.is_empty() {
        return Err("empty suite".into());
    }
    for entry in fs::read_dir(root)? {
        let e = entry?;
        if e.file_name().to_string_lossy().parse::<u64>().is_ok()
            && e.path() != dir
            && e.file_type()?.is_dir()
        {
            return Err("server requires an isolated generation root".into());
        }
    }
    let raw = fs::read(dir.join("manifest.json"))?;
    let manifest = Manifest::unsigned_candidate(&dir, &raw)?;
    manifest.check_directory(dir.file_name().unwrap().to_str().ok_or("generation")?)?;
    let base = fs::read(dir.join("base.lyb"))?;
    let language = fs::read(dir.join("language.lym"))?;
    let g = manifest.load(&base, &language)?;
    let LoadedBrain::Stat(brain) = g.brain else {
        return Err("expected V1 StatBrain".into());
    };
    use lueying_core::v1::Brain;
    let assets = lueying_core::v1::Assets {
        digest: g.digests[0],
        brain: brain.contract(),
    };
    let engine = lueying_core::v1::solver::CandidateEngine::new(g.lex, *brain, Default::default());
    let releases = Releases::configured()?;
    let mut reports = Vec::new();
    let mut mismatches = String::from("case_id\tmismatch\n");
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for c in cases {
        let mut trace = Trace::default();
        match c.layer {
            Layer::CoreSession => session::run(&engine, &assets, &c, &mut trace)?,
            Layer::ServerPaired => server::run(&releases, &c, &mut trace)?,
            Layer::WinKeys => {
                for step in &c.steps {
                    let K::Letter(ch) = step.keys()?[0] else {
                        unreachable!()
                    };
                    trace.frames.push(json!({"passthrough":!lueying_win_keys::is_segment_key(ch.to_ascii_uppercase() as u32)}))
                }
            }
            Layer::Tsf => {}
        }
        if c.layer != Layer::Tsf && trace.frames.len() != c.steps.len() {
            return Err("incomplete trace".into());
        }
        trace.compare(&c);
        let status = if c.layer == Layer::Tsf {
            skipped += 1;
            "skipped_layer"
        } else if trace.errors.is_empty() {
            passed += 1;
            "pass"
        } else {
            failed += 1;
            "mismatch"
        };
        for error in &trace.errors {
            mismatches.push_str(&format!("{}\t{error}\n", c.case_id))
        }
        reports.push(json!({
            "case_id": c.case_id,
            "status": status,
            "frames": trace.frames,
            "errors": trace.errors,
            "probes": trace.probes,
        }));
    }
    let summary = json!({
        "passed": passed,
        "failed": failed,
        "skipped_layer": skipped,
        "cases_sha256": hex(&sha(data.as_bytes())),
        "manifest_sha256": hex(&sha(&raw)),
    });
    reports.push(summary.clone());
    for name in ["--out", "--mismatch"] {
        if let Some(parent) = opts[name].parent() {
            fs::create_dir_all(parent)?
        }
    }
    let mut out = fs::File::create(opts["--out"])?;
    for row in reports {
        writeln!(out, "{row}")?
    }
    fs::write(opts["--mismatch"], mismatches)?;
    println!("{summary}");
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUITE: &str = include_str!("../../../tools/eval_scaffold/cases/process-v1.jsonl");

    #[test]
    fn shipped_cases_are_valid() {
        let mut ids = BTreeSet::new();
        for line in SUITE.lines() {
            let c: Case = serde_json::from_str(line).unwrap();
            c.validate().unwrap();
            assert!(ids.insert(c.case_id));
        }
        assert!(!ids.is_empty());
    }

    #[test]
    fn invalid_cases_fail_before_execution() {
        let sample: V = serde_json::from_str(SUITE.lines().next().unwrap()).unwrap();
        let invalid = |value| match serde_json::from_value::<Case>(value) {
            Ok(c) => c.validate().is_err(),
            Err(_) => true,
        };
        for op in [
            json!({"op":"unknown"}),
            json!({"op":"key","key":"unknown"}),
            json!({"op":"pick","index":0,"publication_revision":7}),
            json!({"op":"focus","focused":true,"session":1}),
        ] {
            let mut c = sample.clone();
            c["steps"][0] = op;
            assert!(invalid(c));
        }
        let mut c = sample.clone();
        c["expect"].as_array_mut().unwrap().pop();
        assert!(invalid(c));
        let mut c = sample;
        c["expect"][0].as_object_mut().unwrap().remove("page");
        assert!(invalid(c));
    }
}
