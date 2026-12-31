use serde_json::Value;

use crate::js;

const APART: f64 = 100.0;
const QUIET_CHANGE: f64 = 1.0;
const UNSURE: f64 = 0.3;

pub struct Tuning {
    most_branches: usize,
    most_distance: f64,
    first_threshold: f64,
    threshold_step: f64,
    divisor: f64,
    filters_segments: bool,
    adds_last_edge: bool,
    only_backwards: bool,
    only_long: bool,
    skips_sequential: bool,
    weights: [f64; 6],
}

impl Tuning {
    pub fn new(config: &Value) -> Self {
        let number = |name: &str, usual: f64| js::at(config, name).as_f64().unwrap_or(usual);
        let yes = |name: &str| js::at(config, name).as_bool();
        Self {
            most_branches: number("maxBranches", 4.0) as usize,
            most_distance: number("maxBranchThreshold", 80.0),
            first_threshold: number("branchThresholdStart", 10.0),
            threshold_step: number("branchThresholdStep", 5.0).max(1.0),
            divisor: number("branchTargetDivisor", 6.0),
            filters_segments: yes("useFilteredSegments").unwrap_or(true),
            adds_last_edge: yes("addLastEdge").unwrap_or(true),
            only_backwards: yes("justBackwards").unwrap_or(false),
            only_long: yes("justLongBranches").unwrap_or(false),
            skips_sequential: yes("removeSequentialBranches").unwrap_or(true),
            weights: [
                number("timbreWeight", 1.0),
                number("pitchWeight", 10.0),
                number("loudStartWeight", 1.0),
                number("loudMaxWeight", 1.0),
                number("durationWeight", 100.0),
                number("confidenceWeight", 1.0),
            ],
        }
    }
}

#[derive(Clone)]
struct Segment {
    start: f64,
    duration: f64,
    confidence: f64,
    loudness_start: f64,
    loudness_max: f64,
    timbre: Vec<f64>,
    pitches: Vec<f64>,
}

pub struct Span {
    pub start: f64,
    pub duration: f64,
}

pub struct Analysis {
    pub beats: Vec<Span>,
    bars: Vec<Span>,
    segments: Vec<Segment>,
}

#[derive(Clone, Copy)]
struct Edge {
    to: usize,
    distance: f64,
}

#[derive(Default)]
struct Beat {
    place: usize,
    segments: Vec<usize>,
    similar: Vec<Edge>,
    branches: Vec<Edge>,
    reach: usize,
}

pub struct Branches {
    pub from: Vec<Vec<usize>>,
    pub last: usize,
}

fn apart(one: &[f64], other: &[f64], count: usize) -> f64 {
    let at = |list: &[f64], index: usize| list.get(index).copied().unwrap_or_default();
    (0..count).map(|index| (at(other, index) - at(one, index)).powi(2)).sum::<f64>().sqrt()
}

impl Analysis {
    pub fn read(value: &Value) -> Option<Self> {
        let list = |name: &str| js::at(value, name).as_array().map(Vec::as_slice).unwrap_or_default();
        let number = |value: &Value, name: &str| js::at(value, name).as_f64().unwrap_or_default();
        let numbers = |value: &Value, name: &str| -> Vec<f64> {
            js::at(value, name).as_array().into_iter().flatten().map(|item| item.as_f64().unwrap_or_default()).collect()
        };
        let spans = |name: &str| -> Vec<Span> {
            let span = |value: &Value| Span { start: number(value, "start"), duration: number(value, "duration") };
            list(name).iter().map(span).collect()
        };
        let segment = |value: &Value| Segment {
            start: number(value, "start"),
            duration: number(value, "duration"),
            confidence: number(value, "confidence"),
            loudness_start: number(value, "loudness_start"),
            loudness_max: number(value, "loudness_max"),
            timbre: numbers(value, "timbre"),
            pitches: numbers(value, "pitches"),
        };
        let segments: Vec<Segment> = list("segments").iter().map(segment).collect();
        let beats = spans("beats");
        (!beats.is_empty() && !segments.is_empty()).then(|| Self { beats, bars: spans("bars"), segments })
    }

    fn merged_segments(&self) -> Vec<Segment> {
        let mut merged: Vec<Segment> = Vec::with_capacity(self.segments.len());
        for segment in &self.segments {
            match merged.last_mut() {
                Some(last) if apart(&segment.timbre, &last.timbre, 3) < QUIET_CHANGE && segment.confidence < UNSURE => {
                    last.duration += segment.duration;
                }
                _ => merged.push(segment.clone()),
            }
        }
        merged
    }

    fn places(&self) -> Vec<usize> {
        let (mut bar, mut place) = (0, 0);
        let place_of = |beat: &Span| {
            while bar + 1 < self.bars.len() && beat.start >= self.bars[bar].start + self.bars[bar].duration {
                bar += 1;
                place = 0;
            }
            place += usize::from(!self.bars.is_empty());
            place.saturating_sub(1)
        };
        self.beats.iter().map(place_of).collect()
    }

    fn heard(&self, segments: &[Segment]) -> Vec<Beat> {
        let mut first = 0;
        let beat = |(beat, place): (&Span, usize)| {
            while segments.get(first).is_some_and(|segment| segment.start + segment.duration <= beat.start) {
                first += 1;
            }
            let ends = beat.start + beat.duration;
            let heard = (first..segments.len()).take_while(|index| segments[*index].start < ends).collect();
            Beat { place, segments: heard, ..Beat::default() }
        };
        self.beats.iter().zip(self.places()).map(beat).collect()
    }

    pub fn branches(&self, tuning: &Tuning) -> Branches {
        let merged = tuning.filters_segments.then(|| self.merged_segments());
        let segments = merged.as_deref().unwrap_or(&self.segments);
        let mut beats = self.heard(segments);
        compare(&mut beats, segments, tuning);
        let wanted = (beats.len() as f64 / tuning.divisor).floor();
        let mut threshold = tuning.first_threshold;
        while threshold < tuning.most_distance {
            if (choose(&mut beats, threshold, tuning) as f64) >= wanted {
                break;
            }
            threshold += tuning.threshold_step;
        }
        if tuning.adds_last_edge {
            add_long_way_back(&mut beats, threshold);
        }
        spread_reach(&mut beats);
        let last = last_exit(&beats);
        for beat in &mut beats[..last] {
            beat.branches.retain(|edge| edge.to < last);
        }
        if tuning.skips_sequential {
            drop_parallel(&mut beats, last);
        }
        Branches { from: beats.iter().map(|beat| beat.branches.iter().map(|edge| edge.to).collect()).collect(), last }
    }
}

fn distance(one: &Segment, other: &Segment, weights: &[f64; 6]) -> f64 {
    let parts = [
        apart(&one.timbre, &other.timbre, one.timbre.len()),
        apart(&one.pitches, &other.pitches, one.pitches.len()),
        (one.loudness_start - other.loudness_start).abs(),
        (one.loudness_max - other.loudness_max).abs(),
        (one.duration - other.duration).abs(),
        (one.confidence - other.confidence).abs(),
    ];
    parts.iter().zip(weights).map(|(part, weight)| part * weight).sum()
}

fn compare(beats: &mut [Beat], segments: &[Segment], tuning: &Tuning) {
    let similar: Vec<Vec<Edge>> = beats
        .iter()
        .enumerate()
        .map(|(from, beat)| {
            let far = |other: &Beat| {
                let sum: f64 = beat
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(index, one)| match other.segments.get(index) {
                        Some(two) if one != two => distance(&segments[*one], &segments[*two], &tuning.weights),
                        _ => APART,
                    })
                    .sum();
                sum / beat.segments.len() as f64 + if beat.place == other.place { 0.0 } else { APART }
            };
            let others = beats.iter().enumerate().filter(|(to, _)| *to != from && !beat.segments.is_empty());
            let mut edges: Vec<Edge> = others.map(|(to, other)| Edge { to, distance: far(other) }).collect();
            edges.retain(|edge| edge.distance < tuning.most_distance);
            edges.sort_by(|one, other| one.distance.total_cmp(&other.distance));
            edges.truncate(tuning.most_branches);
            edges
        })
        .collect();
    for (beat, similar) in beats.iter_mut().zip(similar) {
        beat.similar = similar;
    }
}

fn choose(beats: &mut [Beat], threshold: f64, tuning: &Tuning) -> usize {
    let long = beats.len() / 5;
    let mut count = 0;
    for (from, beat) in beats.iter_mut().enumerate() {
        let allowed = |edge: &&Edge| {
            !(tuning.only_backwards && edge.to > from || tuning.only_long && edge.to.abs_diff(from) < long)
                && edge.distance <= threshold
        };
        beat.branches = beat.similar.iter().filter(allowed).copied().collect();
        count += usize::from(!beat.branches.is_empty());
    }
    count
}

fn add_long_way_back(beats: &mut [Beat], threshold: f64) {
    let back = |from: usize, edge: &Edge| from.saturating_sub(edge.to);
    let longest = beats
        .iter()
        .enumerate()
        .flat_map(|(from, beat)| beat.branches.iter().map(move |edge| back(from, edge)))
        .max()
        .unwrap_or_default();
    let most = if longest * 100 < beats.len() * 50 { 65.0 } else { 55.0 };
    let mut best: Option<(usize, Edge)> = None;
    for (from, beat) in beats.iter().enumerate() {
        for edge in beat.similar.iter().filter(|edge| edge.to < from && edge.distance < most) {
            if best.is_none_or(|(known, found)| back(from, edge) > back(known, &found)) {
                best = Some((from, *edge));
            }
        }
    }
    if let Some((from, edge)) = best.filter(|(_, edge)| edge.distance > threshold) {
        beats[from].branches.push(edge);
    }
}

fn spread_reach(beats: &mut [Beat]) {
    let count = beats.len();
    for (index, beat) in beats.iter_mut().enumerate() {
        beat.reach = count - index;
    }
    for _ in 0..1000 {
        let mut changed = false;
        for index in 0..count {
            let next = beats.get(index + 1).map(|beat| beat.reach);
            let farthest = beats[index].branches.iter().map(|edge| beats[edge.to].reach).chain(next).max();
            let Some(farthest) = farthest.filter(|farthest| *farthest > beats[index].reach) else { continue };
            changed = true;
            for beat in &mut beats[..=index] {
                beat.reach = beat.reach.max(farthest);
            }
        }
        if !changed {
            break;
        }
    }
}

fn last_exit(beats: &[Beat]) -> usize {
    let (mut last, mut longest) = (0, 0.0);
    for (index, beat) in beats.iter().enumerate().rev() {
        let reach = (beat.reach as f64 - (beats.len() - index) as f64) * 100.0 / beats.len() as f64;
        if reach > longest && !beat.branches.is_empty() {
            (last, longest) = (index, reach);
            if reach >= 50.0 {
                break;
            }
        }
    }
    last
}

fn drop_parallel(beats: &mut [Beat], last: usize) {
    for index in (1..beats.len()).rev().filter(|index| *index != last) {
        let (before, beat) = beats.split_at_mut(index);
        let before = &before[index - 1].branches;
        beat[0].branches.retain(|edge| !before.iter().any(|other| other.to + 1 == edge.to));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branches_match_the_original() {
        let cases = include_str!("../../../tests/jukebox.jsonl").lines();
        let cases: Vec<Value> = cases.filter_map(|line| serde_json::from_str(line).ok()).collect();
        assert_eq!(cases.len(), 12);
        for (index, case) in cases.iter().enumerate() {
            let analysis =
                Analysis::read(&case["analysis"]).map(|analysis| analysis.branches(&Tuning::new(&case["config"])));
            let found = analysis.map(|branches| (Value::from(branches.last), Value::from(branches.from)));
            assert_eq!(found, Some((case["last"].clone(), case["neighbors"].clone())), "case {index}");
        }
    }
}
