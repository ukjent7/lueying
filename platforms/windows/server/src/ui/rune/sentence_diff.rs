//! Display-only cues for nearby sentence alternatives in the expanded grid.

use std::ops::Range;

use rune_text::Run;

use super::*;

pub(super) struct GridLabel {
    pub(super) text: String,
    pub(super) x: f32,
    pub(super) marker: Option<(f32, f32)>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Reveal {
    #[default]
    Steady,
    Waiting {
        until: f64,
    },
    Revealing,
}

pub(super) enum RevealEvent {
    Expand { now: f64 },
    Reset,
    Tick { now: f64, instant: bool },
}

impl Reveal {
    pub(super) fn step(&mut self, event: RevealEvent, tx: &mut Tx) -> bool {
        match event {
            RevealEvent::Expand { now } => {
                let until = now + 0.30;
                *self = Self::Waiting { until };
                tx.wake_at(until);
                true
            }
            RevealEvent::Reset => {
                let changed = *self != Self::Steady;
                *self = Self::Steady;
                changed
            }
            RevealEvent::Tick { now, instant } => {
                if instant {
                    return self.step(RevealEvent::Reset, tx);
                }
                if matches!(*self, Self::Waiting { until } if now >= until) {
                    *self = Self::Revealing;
                    tx.animated();
                    true
                } else {
                    false
                }
            }
        }
    }
}

fn han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

fn sentence(text: &str) -> bool {
    text.chars().count() >= 7 && text.chars().all(han)
}

pub(super) fn reference(grid: &[panel::GridItem]) -> Option<&str> {
    grid.iter()
        .map(|item| item.text.as_str())
        .find(|s| sentence(s))
}

fn difference(reference: &str, candidate: &str) -> Option<Range<usize>> {
    if reference == candidate || !sentence(candidate) {
        return None;
    }
    let head: usize = reference
        .chars()
        .zip(candidate.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let tail: usize = reference[head..]
        .chars()
        .rev()
        .zip(candidate[head..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let changed = head..candidate.len() - tail;
    let old_count = reference[head..reference.len() - tail].chars().count();
    let new_count = candidate[changed.clone()].chars().count();
    (!changed.is_empty() && old_count <= 2 && new_count <= 2).then_some(changed)
}

const ELLIPSIS: &str = "\u{2026}";

fn cropped(text: &str, visible: Range<usize>, changed: &Range<usize>) -> (String, Range<usize>) {
    let leading = if visible.start == 0 { "" } else { ELLIPSIS };
    let trailing = if visible.end == text.len() {
        ""
    } else {
        ELLIPSIS
    };
    let start = leading.len() + changed.start - visible.start;
    (
        format!("{leading}{}{trailing}", &text[visible]),
        start..start + changed.len(),
    )
}

fn visible_label(
    text: &str,
    changed: Option<Range<usize>>,
    budget: f32,
    size: f32,
    meas: &dyn Measure,
) -> (String, Option<Range<usize>>) {
    let ordinary = panel::ellipsize(text, budget, size, meas);
    let Some(changed) = changed else {
        return (ordinary, None);
    };
    if ordinary == text {
        return (ordinary, Some(changed));
    }
    if let Some((head, tail)) = ordinary.split_once(ELLIPSIS) {
        if changed.end <= head.len() {
            return (ordinary, Some(changed));
        }
        if changed.start >= text.len() - tail.len() && !tail.is_empty() {
            let start = ordinary.len() - (text.len() - changed.start);
            return (ordinary, Some(start..start + changed.len()));
        }
    }
    // The ordinary middle ellipsis hid some of the changed glyphs. Keep their
    // neighborhood, marking each omitted edge, rather than underlining an ellipsis.
    let mut visible = changed.clone();
    let mut best = cropped(text, visible.clone(), &changed);
    if meas.width(&best.0, size) > budget {
        return (ordinary, None);
    }
    let mut prefer_left = true;
    loop {
        let left = text[..visible.start]
            .char_indices()
            .next_back()
            .map(|(i, _)| i..visible.end);
        let right = text[visible.end..]
            .chars()
            .next()
            .map(|c| visible.start..visible.end + c.len_utf8());
        let choices = if prefer_left {
            [left, right]
        } else {
            [right, left]
        };
        let mut next = None;
        for span in choices.into_iter().flatten() {
            let trial = cropped(text, span.clone(), &changed);
            if meas.width(&trial.0, size) <= budget {
                next = Some((span, trial));
                break;
            }
        }
        let Some((span, trial)) = next else {
            break;
        };
        prefer_left = span.start == visible.start;
        visible = span;
        best = trial;
    }
    (best.0, Some(best.1))
}

pub(super) fn grid_label(
    s: &Candidate,
    reference: Option<&str>,
    candidate: &str,
    rect: Rect,
    metrics: &Metrics,
) -> GridLabel {
    let pad = panel::GRID_TEXT_PAD * metrics.scale();
    let budget = (rect.width() - 2.0 * pad).max(1.0);
    let changed = reference.and_then(|reference| difference(reference, candidate));
    let (text, changed) = visible_label(candidate, changed, budget, metrics.text, s);
    let shown_width = s.text_width(&text, metrics.text);
    let x = ((rect.width() - shown_width) / 2.0).max(pad).floor();
    let marker = changed.and_then(|range| {
        let run = s.ink.borrow_mut().run_layout(
            &Run::new(text.as_str()),
            TextStyle::new(metrics.text, 400.0),
            MEASURE_SCALE,
        );
        let left = run.x(range.start)? / MEASURE_SCALE;
        let right = if range.end == text.len() {
            shown_width
        } else {
            run.x(range.end)? / MEASURE_SCALE
        };
        let right = right.min(shown_width);
        let inset = 0.75 * metrics.scale();
        (right - left > inset * 2.0).then_some((x + left + inset, right - left - inset * 2.0))
    });
    GridLabel { text, x, marker }
}

#[cfg(test)]
mod tests;
