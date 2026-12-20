//! A signed manifest verifier supplies both expected file digests. Validate
//! the actual buffers used by the engines, including embedded GPU-kit inputs.
use super::{
    brain_neural::{Bundle, NeuralBrain, Probe},
    brain_phrase::PhraseBrain,
    brain_stat::{Calibration, StatBrain, paired},
    calibration::sha,
    channel::Lexicon,
    *,
};

pub enum LoadedBrain<'a> {
    Stat(StatBrain<'a>),
    Neural(Box<NeuralBrain<'a>>),
    Phrase(Box<PhraseBrain<'a>>),
}

pub fn load_generation<'a>(
    base: &'a [u8],
    language: &'a [u8],
    expected: [Digest; 2],
) -> Result<(Lexicon<'a>, LoadedBrain<'a>), &'static str> {
    if [sha(base), sha(language)] != expected
        || base.len() < 112
        || language.len() < 112
        || base[24..104] != language[24..104]
    {
        return Err("generation integrity");
    }
    let (lex, mut brain) = paired(base, language, [0; 32])?;
    let [section28, table, model, vocab, inputs] =
        brain.lm.as_ref().ok_or("missing language")?.components();
    let calibration = table
        .get(8..40)
        .ok_or("missing calibration")?
        .try_into()
        .unwrap();
    let table_sha = sha(table);
    if model.is_empty() {
        if !section28.is_empty() || !vocab.is_empty() {
            return Err("partial neural generation");
        }
        brain.calibration = Calibration::parse(table, table_sha, calibration)?;
        if !brain.calibration.margin() || brain.calibration.validated.is_empty() {
            return Err("unknown statistical calibration");
        }
        if inputs.starts_with(b"PGR1") {
            let phrase = PhraseBrain::load(brain, inputs).map_err(|x| x.0)?;
            return Ok((lex, LoadedBrain::Phrase(Box::new(phrase))));
        }
        if !inputs.is_empty() {
            return Err("partial neural generation");
        }
        return Ok((lex, LoadedBrain::Stat(brain)));
    }
    let probes: Vec<Probe> = serde_json::from_slice(inputs).map_err(|_| "invalid probe inputs")?;
    let bundle = Bundle {
        model,
        table,
        section28,
        vocab,
        probes: &probes,
        model_sha: sha(model),
        table_sha,
        probe_sha: sha(section28),
        calibration,
    };
    let net = NeuralBrain::load_bundle(brain, bundle).map_err(|x| x.0)?;
    Ok((lex, LoadedBrain::Neural(Box::new(net))))
}

#[cfg(test)]
#[test]
fn reject_short_and_mixed() {
    for n in 0..113 {
        let b = vec![0; n];
        assert!(load_generation(&b, &b, [sha(&b); 2]).is_err());
    }
    let mut a = [0; 112];
    let b = a;
    a[40] = 1;
    assert!(matches!(
        load_generation(&a, &b, [sha(&a), sha(&b)]),
        Err("generation integrity")
    ));
}
