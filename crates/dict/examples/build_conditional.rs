//! Offline LYCM builder. Input is one Han run per line with optional true
//! terminal punctuation. No joins across runs or synthetic ends at line breaks.
use lueying_dict::{Dictionary, conditional::*, readings};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
};
type Table = HashMap<u64, [i16; 2]>;
type Window = [u16; 5];
fn quant(v: f64) -> i16 {
    (v * SCALE).round().clamp(-32767., 32767.) as i16
}

fn lower(table: &Table, row: &[u16]) -> f64 {
    if row.is_empty() {
        return (-20f64).exp();
    }
    if let Some(&[p, _]) = table.get(&char_key(row))
        && p != EMPTY
    {
        return (f64::from(p) / SCALE).exp();
    }
    let w = table
        .get(&char_key(&row[1..]))
        .map_or(0., |r| f64::from(r[1]) / SCALE);
    w.exp() * lower(table, &row[..row.len() - 1])
}

// Sorted newest-first, so distinct left extensions of every suffix are adjacent.
// Modified Kneser-Ney (Chen & Goodman): D1, D2, D3+ per order.
// Pruned children return their entire mass to the interpolation term.
fn train(windows: &mut [Window], table: &mut Table) {
    windows.sort_unstable();
    for n in 1..=5 {
        let mut hist = HashMap::<u64, (usize, f64)>::new();
        let mut rows = Vec::new();
        let mut counts = [0usize; 5];
        for group in windows.chunk_by(|a, b| a[..n] == b[..n]) {
            let row = group[0];
            if row[n - 1] == 0 {
                continue;
            }
            let c = if n == 5 {
                group.len()
            } else {
                group.chunk_by(|a, b| a[n] == b[n]).count()
            };
            if c < 5 {
                counts[c] += 1;
            }
            let h = char_key(&row[1..n]);
            hist.entry(h).or_default().0 += c;
            // Prune on raw support, not the number of distinct left extensions.
            if group.len() >= [0, 1, 2, 4, 6, 8][n] {
                rows.push((row, c));
            }
        }
        let y = counts[1] as f64 / (counts[1] + 2 * counts[2]) as f64;
        let mut discounts = [0.; 4];
        for i in 1..=3 {
            if counts[i] > 0 && counts[i + 1] > 0 {
                discounts[i] = (i as f64
                    - (i + 1) as f64 * y * counts[i + 1] as f64 / counts[i] as f64)
                    .clamp(0., i as f64);
            } else {
                discounts[i] = 0.75;
            }
        }
        eprintln!("order {n}: {} records, D={discounts:?}", rows.len());
        let discounted = |c: usize| c as f64 - discounts[c.min(3)];
        if n > 1 {
            for (row, c) in &rows {
                hist.get_mut(&char_key(&row[1..n])).unwrap().1 += discounted(*c);
            }
            for (&key, &(total, mass)) in &hist {
                if mass > 0. {
                    table.entry(key).or_insert([EMPTY, 0])[1] =
                        quant((-mass / total as f64).ln_1p()).min(-1);
                }
            }
        }
        for (row, c) in rows {
            let (total, mass) = hist[&char_key(&row[1..n])];
            let p = if n == 1 {
                c as f64 / (total + 1) as f64
            } else {
                (discounted(c) + (total as f64 - mass) * lower(table, &row[..n - 1])) / total as f64
            };
            table.insert(char_key(&row[..n]), [quant(p.ln()), 0]);
        }
    }
}

fn internal(
    words: &[&str],
    ids: &HashMap<&str, usize>,
    uni: &[usize],
    dict: &Dictionary,
    pairs: &mut HashMap<(usize, usize), (usize, f64)>,
) {
    let keys = dict
        .modern()
        .unwrap()
        .reading_keys_for(&words.iter().copied().collect());
    let total = uni.iter().sum::<usize>() as f64;
    for (idx, &word) in words.iter().enumerate() {
        let n = word.len() / 3;
        if !(2..=8).contains(&n) || uni[idx] < 10 {
            continue;
        }
        let Some(key) = keys.get(word) else { continue };
        // Require a primary reading throughout and agreement with every part.
        if !word
            .chars()
            .zip(key.split('\''))
            .all(|(c, s)| readings::primary(c).first() == Some(&s))
        {
            continue;
        }
        let mut splits = Vec::new();
        for mask in 1..(1 << (n - 1)) {
            let mut path = Vec::new();
            let mut start = 0;
            let mut score = 0.;
            for end in 1..=n {
                if end < n && mask & (1 << (end - 1)) == 0 {
                    continue;
                }
                let part = &word[start * 3..end * 3];
                let Some(&id) = ids.get(part) else { break };
                if uni[id] == 0
                    || !keys.get(part).is_some_and(|k| {
                        k.split('\'')
                            .eq(key.split('\'').skip(start).take(end - start))
                    })
                {
                    break;
                }
                path.push(id);
                score += (uni[id] as f64 / total).ln();
                start = end;
            }
            // Avoid spelling long names as runs of unrelated singletons.
            if start == n && (n == 2 || path.len() < n) {
                splits.push((score, path));
            }
        }
        splits.sort_by(|a, b| b.0.total_cmp(&a.0));
        splits.truncate(3);
        let z: f64 = splits.iter().map(|s| s.0.exp()).sum();
        for (score, path) in splits {
            let mass = 0.1 * uni[idx] as f64 * score.exp() / z / (path.len() - 1) as f64;
            for p in path.windows(2) {
                pairs.entry((p[0], p[1])).or_default().1 += mass;
            }
        }
    }
}
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let (dict, errors) = Dictionary::from_path(Path::new(&args[1])).unwrap();
    assert_eq!(errors, 0);
    let words: Vec<_> = dict
        .modern()
        .unwrap()
        .iter()
        .map(|e| e.word)
        .filter(|s| s.chars().all(|c| ('一'..='鿿').contains(&c)))
        .collect();
    let ids: HashMap<_, _> = words.iter().enumerate().map(|(i, &w)| (w, i)).collect();
    let mut uni = vec![0usize; words.len()];
    let mut pairs = HashMap::<(usize, usize), (usize, f64)>::new();
    let mut windows = Vec::new();
    for line in BufReader::new(fs::File::open(&args[2]).unwrap()).lines() {
        let line = line.unwrap();
        let mut win = [0; 5];
        let text = line.trim_end_matches(['。', '！', '？', '!', '?']);
        assert!(
            text.chars().all(|c| ('一'..='鿿').contains(&c)),
            "expected Han run"
        );
        for ch in line.chars() {
            win.rotate_right(1);
            win[0] = if ('一'..='鿿').contains(&ch) {
                ch as u16
            } else {
                END
            };
            windows.push(win);
        }
        let mut text = text;
        let mut prev = None;
        while !text.is_empty() {
            let (len, id) = (1..=(text.len() / 3).min(8))
                .rev()
                .find_map(|n| ids.get(&text[..n * 3]).map(|&i| (n, Some(i))))
                .unwrap_or((1, None));
            if let Some(i) = id {
                uni[i] += 1;
                if let Some(p) = prev {
                    pairs.entry((p, i)).or_default().0 += 1;
                }
            }
            prev = id;
            text = &text[len * 3..];
        }
    }
    eprintln!("{} windows, {} pairs", windows.len(), pairs.len());
    internal(&words, &ids, &uni, &dict, &mut pairs);
    let total = uni.iter().sum::<usize>() as f64;
    let mut table = Table::new();
    let mut extra = vec![0.; words.len()];
    for (&(l, _), &(_, v)) in &pairs {
        extra[l] += v;
    }
    for ((l, r), (count, v)) in pairs {
        let prior = uni[r] as f64 / total;
        let gain = |c: f64, den: f64| {
            let p = (c + 10. * prior) / (den + 10.);
            quant((p / prior).ln().clamp(-3., 3.) * c / (c + 10.))
        };
        let c = count as f64;
        if c + v >= 3. {
            table.insert(
                pair_key(words[l], words[r]),
                [
                    gain(c, uni[l] as f64),
                    gain(c + v, uni[l] as f64 + extra[l]),
                ],
            );
        }
    }
    train(&mut windows, &mut table);
    let slots = table.len() * 3 / 2 + 1;
    let mut body = vec![0; slots * SLOT];
    let mut entries: Vec<_> = table.into_iter().collect();
    entries.sort_unstable();
    for (key, [p, w]) in entries {
        let mut at = slot(key, slots);
        while body[at * SLOT..at * SLOT + 8] != [0; 8] {
            at = (at + 1) % slots;
        }
        let row = &mut body[at * SLOT..][..SLOT];
        row[..8].copy_from_slice(&key.to_le_bytes());
        row[8..10].copy_from_slice(&p.to_le_bytes());
        row[10..].copy_from_slice(&w.to_le_bytes());
    }
    let temp = format!("{}.incoming", args[3]);
    let mut file = fs::File::create(&temp).unwrap();
    file.write_all(MAGIC).unwrap();
    file.write_all(&(slots as u64).to_le_bytes()).unwrap();
    file.write_all(&checksum(&body).to_le_bytes()).unwrap();
    file.write_all(&body).unwrap();
    drop(file);
    fs::rename(temp, &args[3]).unwrap();
}
