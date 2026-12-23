//! Offline Core loader. Use `MODE [KEY] DIRECTORY`. The four frames are
//! manifest, signature (empty without KEY), base and language.
use lueying_core::v1::generation::{Manifest, public_key};
use std::io::{self, Read};

fn frame(reader: &mut impl Read, max: u32) -> Result<Vec<u8>, &'static str> {
    let mut len = [0; 4];
    reader.read_exact(&mut len).map_err(|_| "missing frame")?;
    let n = u32::from_le_bytes(len);
    if n > max {
        return Err("oversized frame");
    }
    let mut data = vec![0; n as usize];
    reader.read_exact(&mut data).map_err(|_| "short frame")?;
    Ok(data)
}

fn verify() -> Result<(), &'static str> {
    let mut stream = io::stdin().lock();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args == ["phrase"] {
        let bytes = frame(&mut stream, 64 * 1024 * 1024)?;
        lueying_core::v1::brain_phrase::PhraseModel::parse(&bytes)?;
        println!("verified");
        return Ok(());
    }
    let (mode, key, directory) = match args.as_slice() {
        [mode, directory] => (mode, None, directory),
        [mode, key, directory] => (mode, Some(public_key(key)?), directory),
        _ => return Err("expected mode, optional key, directory"),
    };
    let raw = frame(&mut stream, 65536)?;
    let sig = frame(&mut stream, 64)?;
    let manifest = match mode.as_str() {
        "release" => Manifest::release(&raw, &sig, key)?,
        "candidate" => Manifest::candidate(&raw, &sig, key)?,
        _ => return Err("invalid verification mode"),
    };
    manifest.check_directory(directory)?;
    let base = frame(&mut stream, 536870912)?;
    let language = frame(&mut stream, 536870912)?;
    if !matches!(stream.read(&mut [0]), Ok(0)) {
        return Err("trailing input");
    }
    manifest.load(&base, &language)?;
    println!("verified");
    Ok(())
}

fn main() {
    if let Err(reason) = verify() {
        eprintln!("{reason}");
        std::process::exit(1);
    }
}
