//! MIDI Merge: what a record pass played, written into the MIDI already on a track.
//!
//! With MIDI Merge on, recorded MIDI is added to what the track already holds: no MIDI clip is
//! overwritten and the existing clip boundaries stay, while new clips are made only for the gaps
//! between them. MIDI Merge Release mode decides how recorded controllers are written.

use super::{MergeRelease, Range, Samples, Session, TrackId};
use soundcraft_midi::{CtrlEvent, CtrlKind, Note, Sequence, SysExEvent};
use soundcraft_model::{ClipContent, ClipId};
use std::collections::HashMap;

/// A controller of one channel: what MIDI Merge Release mode applies to. `None` for the kinds it
/// does not: program changes and polyphonic aftertouch, which are merged as they are. The
/// continuous controllers are volume, pan, pitch bend, mono aftertouch and controllers 0–127.
fn controller(c: &CtrlEvent) -> Option<(u8, u8, u8)> {
    match c.kind {
        CtrlKind::Cc(n) => Some((c.channel, 0, n)),
        CtrlKind::PitchBend => Some((c.channel, 1, 0)),
        CtrlKind::ChannelPressure => Some((c.channel, 2, 0)),
        CtrlKind::PolyPressure(_) | CtrlKind::Program => None,
    }
}

/// The release mode of a pass and, for Latch, the value each controller was left at by the
/// rounds merged so far: Latch goes on writing it over the later rounds of a loop until the pass
/// stops.
pub(super) struct Latch {
    release: MergeRelease,
    last: HashMap<(u8, u8, u8), CtrlEvent>,
}

impl Latch {
    pub(super) fn new(release: MergeRelease) -> Self {
        Self { release, last: HashMap::new() }
    }
}

/// A clip on the track that the pass merges into.
struct Host {
    id: ClipId,
    /// Its start and end in ticks of the timeline.
    from: i64,
    to: i64,
    span: Range,
    /// Shorter than a tick (`to` was made a tick past `from`): a note in it would end at its
    /// start on playback.
    short: bool,
}

/// Merge `seq` (in ticks from the start of `range`) into the MIDI clips of `track`'s playlist that
/// the range covers, and fill the parts of the range that no such clip covers with new clips
/// (named `name`) that hold what was played there. `until` is where the pass stopped, for Latch.
/// Returns the clips made and the clips merged into. `played` has the notes of `seq` as played,
/// in the same order, when Input Quantize moved any: Restore Performance gives those back.
///
/// - SysEx messages go where controllers would.
/// - Each note goes into the clip its start is in (the later-starting clip where they overlap: the
///   one on top); each controller into the clip its tick is in. Clip boundaries do not change. A
///   clip shorter than a tick, which would end such a note at its start, takes a note only when no
///   gap does (a controller there stays in it). A
///   note is stored whole even when it runs past the end of its clip (into a clip after it):
///   a note may run past its clip's end, but playback and MIDI
///   export end every note at its clip's end today, so its tail is not heard.
/// - An edit-locked clip is not merged into, as an edit-locked clip cannot be edited. What was
///   played over it goes into a new clip laid over it, as a replacing take
///   does.
/// - A note played over a note of the same key and channel on the track: the earlier of the two
///   ends where the later starts (a key cannot sound twice); two that start together are one
///   note, as long as the longer of them.
/// - Controllers as the release mode says ([`MergeRelease`]).
pub(super) fn merge_take(
    s: &mut Session,
    track: TrackId,
    name: &str,
    range: Range,
    until: Samples,
    (seq, played): (&Sequence, Option<&[Note]>),
    latch: &mut Latch,
) -> (Vec<ClipId>, Vec<ClipId>) {
    let sr = s.sample_rate;
    let tempo = s.tempo.clone();
    let ticks = |at: Samples| tempo.samples_to_ticks(at, sr);
    let base = ticks(range.start);
    // The end of the range as the take was made: at least a tick past its start, so that what a
    // pass shorter than a tick took in at its start is kept.
    let range_to = ticks(range.end).max(base.saturating_add(1));
    let stop = ticks(until.clamp(range.start, range.end));
    // What was played, on the timeline's ticks.
    // Each note as it is written and as it was played.
    let on_timeline = |n: &Note| Note { start: n.start.saturating_add(base), ..*n };
    let mut notes: Vec<(Note, Note)> =
        seq.notes.iter().enumerate().map(|(i, n)| (on_timeline(n), on_timeline(played.and_then(|p| p.get(i)).unwrap_or(n)))).collect();
    let sysex: Vec<SysExEvent> = seq.sysex.iter().map(|x| SysExEvent { tick: x.tick.saturating_add(base), ..x.clone() }).collect();
    let mut ctrls: Vec<CtrlEvent> = seq.ctrls.iter().map(|c| CtrlEvent { tick: c.tick.saturating_add(base), ..*c }).collect();
    // Latch: a controller latched in an earlier round goes on with its last value from the start
    // of this one, up to its first new value.
    if latch.release == MergeRelease::Latch {
        for (key, last) in &latch.last {
            let first = ctrls.iter().filter(|c| controller(c) == Some(*key)).map(|c| c.tick).min();
            if first != Some(base) {
                ctrls.push(CtrlEvent { tick: base, ..*last });
            }
        }
        ctrls.sort_by_key(|c| c.tick);
    }
    // The span of each controller that the existing events give way to.
    let mut spans: HashMap<(u8, u8, u8), (i64, i64)> = HashMap::new();
    for c in &ctrls {
        if let Some(key) = controller(c) {
            let e = spans.entry(key).or_insert((c.tick, c.tick));
            e.0 = e.0.min(c.tick);
            e.1 = e.1.max(c.tick);
        }
    }
    for (key, span) in &mut spans {
        if latch.release == MergeRelease::Latch {
            // To the stop: the end tick itself is outside the pass.
            span.1 = stop.max(span.1.saturating_add(1)).saturating_sub(1);
            if let Some(last) = ctrls.iter().rev().find(|c| controller(c) == Some(*key)) {
                latch.last.insert(*key, *last);
            }
        }
    }
    let hosts: Vec<Host> = s
        .track(track)
        .map(|t| {
            t.clips()
                .iter()
                .filter(|c| matches!(c.content, ClipContent::Midi { .. }) && !c.edit_locked && c.start < range.end && c.end() > range.start)
                .map(|c| {
                    // At least a tick long, as the range is: a clip shorter than a tick still
                    // takes what is played at its start.
                    let (from, to) = (ticks(c.start), ticks(c.end()));
                    Host { id: c.id, from, to: to.max(from.saturating_add(1)), span: c.range(), short: to <= from }
                })
                .collect()
        })
        .unwrap_or_default();
    // The clips merged into: those that received something and those whose own notes or
    // controllers gave way to it.
    let mut merged: Vec<ClipId> = Vec::new();
    // What Restore Performance gives back for the clips that keep a performance, or need one now
    // that notes Input Quantize moved may join them: what was there, then what was played.
    let mut performances: HashMap<ClipId, Sequence> = hosts
        .iter()
        .filter_map(|h| {
            let kept = s.midi_originals.get(&h.id.0).cloned();
            let before = kept.or_else(|| played.and_then(|_| host_sequence(s, h.id).map(|q| q.clone())))?;
            Some((h.id, before))
        })
        .collect();
    // Existing notes of the same key give way to the new ones, in every clip merged into.
    for h in &hosts {
        let Some(hs) = host_sequence(s, h.id) else { continue };
        let gave_way = give_way(hs, h.from, &mut notes);
        let ctrls_before = hs.ctrls.len();
        let stays = |c: &CtrlEvent| {
            let at = c.tick.saturating_add(h.from);
            !controller(c).and_then(|key| spans.get(&key)).is_some_and(|&(a, b)| at >= a && at <= b)
        };
        hs.ctrls.retain(stays);
        if let Some(p) = performances.get_mut(&h.id) {
            p.ctrls.retain(stays);
        }
        if gave_way || hs.ctrls.len() != ctrls_before {
            note_merged(&mut merged, h.id);
        }
    }
    // The parts of the range no clip merged into covers, and their ticks: what is not merged
    // goes into new clips there.
    let gap_ticks: Vec<(Range, i64, i64)> = gaps(range, hosts.iter().map(|h| h.span))
        .into_iter()
        .map(|gap| (gap, ticks(gap.start), if gap.end == range.end { range_to } else { ticks(gap.end) }))
        .collect();
    let in_gap = |tick: i64| gap_ticks.iter().any(|&(_, from, to)| tick >= from && tick < to);
    // Which clip each event goes into: the latest-starting one that holds its tick. Playback ends
    // a note at its clip's end, so a clip shorter than a tick takes a note only when no gap can.
    let host_of = |tick: i64, note: bool| {
        hosts
            .iter()
            .filter(|h| h.from <= tick && tick < h.to && !(note && h.short && in_gap(tick)))
            .max_by_key(|h| (h.from, h.span.start))
            .map(|h| h.id)
    };
    let (mut loose_notes, mut loose) = (Vec::new(), Sequence::default());
    let from_of = |id: ClipId| hosts.iter().find(|h| h.id == id).map(|h| h.from);
    for (n, as_played) in notes {
        match host_of(n.start, true) {
            Some(id) => {
                if let Some((hs, from)) = host_sequence(s, id).zip(from_of(id)) {
                    hs.notes.push(Note { start: n.start - from, ..n });
                    if let Some(p) = performances.get_mut(&id) {
                        p.notes.push(in_clip(as_played, from));
                    }
                    note_merged(&mut merged, id);
                }
            }
            None => loose_notes.push((n, as_played)),
        }
    }
    for c in ctrls {
        match host_of(c.tick, false) {
            Some(id) => {
                if let Some((hs, from)) = host_sequence(s, id).zip(from_of(id)) {
                    hs.ctrls.push(CtrlEvent { tick: c.tick - from, ..c });
                    if let Some(p) = performances.get_mut(&id) {
                        p.ctrls.push(CtrlEvent { tick: c.tick - from, ..c });
                    }
                    note_merged(&mut merged, id);
                }
            }
            None => loose.ctrls.push(c),
        }
    }
    for x in sysex {
        match host_of(x.tick, false) {
            Some(id) => {
                if let Some((hs, from)) = host_sequence(s, id).zip(from_of(id)) {
                    let x = SysExEvent { tick: x.tick - from, ..x };
                    if let Some(p) = performances.get_mut(&id) {
                        p.sysex.push(x.clone());
                    }
                    hs.sysex.push(x);
                    note_merged(&mut merged, id);
                }
            }
            None => loose.sysex.push(x),
        }
    }
    for h in &hosts {
        if let Some(hs) = host_sequence(s, h.id) {
            hs.sort();
        }
    }
    for (id, mut p) in performances {
        if merged.contains(&id) {
            // Two that start together are one, as in the clip.
            p.remove_duplicates();
            s.midi_originals.insert(id.0, p);
        }
    }
    // The rest goes into new clips over the gaps.
    let made = fill_gaps(s, track, name, &gap_ticks, (&loose_notes, &loose), played.is_some());
    (made, merged)
}

/// Make the notes of `hs`, a clip that starts at the tick `from`, and the new ones of the same key
/// and channel give way to each other: a key cannot sound twice. Whether the clip's notes changed.
fn give_way(hs: &mut Sequence, from: i64, notes: &mut [(Note, Note)]) -> bool {
    let mut gave_way = false;
    let mut kept = Vec::with_capacity(hs.notes.len());
    for mut x in hs.notes.drain(..) {
        x.start = x.start.saturating_add(from);
        let mut keep = true;
        for (n, _) in &mut *notes {
            if n.channel != x.channel || n.pitch != x.pitch || n.start >= x.end() || n.end() <= x.start {
                continue;
            }
            if x.start == n.start {
                // Two that start together are one: the longer stays, as when a sequence's
                // duplicates are removed.
                if x.length > n.length {
                    n.length = x.length;
                }
                keep = false;
                gave_way = true;
            } else if x.start < n.start {
                x.length = n.start - x.start;
                gave_way = true;
            } else {
                n.length = x.start - n.start;
            }
        }
        if keep {
            x.start = x.start.saturating_sub(from);
            kept.push(x);
        }
    }
    hs.notes = kept;
    gave_way
}

/// Where a note that was played at `n` is kept in a clip that starts at the tick `from`.
fn in_clip(n: Note, from: i64) -> Note {
    Note { start: (n.start - from).max(0), ..n }
}

/// New clips over the gaps (`(samples, first tick, end tick)`) that hold what no clip merged into
/// took of the notes (each as written and as played) and of the rest in `loose`. `quantized`: they
/// keep the notes as played for Restore Performance.
fn fill_gaps(
    s: &mut Session,
    track: TrackId,
    name: &str,
    gap_ticks: &[(Range, i64, i64)],
    (notes, loose): (&[(Note, Note)], &Sequence),
    quantized: bool,
) -> Vec<ClipId> {
    let mut made = Vec::new();
    for &(gap, from, to) in gap_ticks {
        let inside = |t: i64| t >= from && t < to;
        let mut piece = Sequence::default();
        let here: Vec<&(Note, Note)> = notes.iter().filter(|(n, _)| inside(n.start)).collect();
        piece.notes.extend(here.iter().map(|(n, _)| Note { start: n.start - from, ..*n }));
        piece.ctrls.extend(loose.ctrls.iter().filter(|c| inside(c.tick)).map(|c| CtrlEvent { tick: c.tick - from, ..*c }));
        piece.sysex.extend(loose.sysex.iter().filter(|x| inside(x.tick)).map(|x| SysExEvent { tick: x.tick - from, ..x.clone() }));
        if piece.notes.is_empty() && piece.ctrls.is_empty() && piece.sysex.is_empty() {
            continue;
        }
        let performance = quantized.then(|| {
            let mut p = Sequence { notes: here.iter().map(|(_, as_played)| in_clip(*as_played, from)).collect(), ..piece.clone() };
            p.sort();
            p
        });
        piece.sort();
        made.push(super::place_take(s, track, name, (gap.start, gap.len()), piece, performance));
    }
    made
}

fn note_merged(merged: &mut Vec<ClipId>, id: ClipId) {
    if !merged.contains(&id) {
        merged.push(id);
    }
}

/// The sequence of the MIDI clip `id`.
fn host_sequence(s: &mut Session, id: ClipId) -> Option<&mut Sequence> {
    match &mut s.find_clip_mut(id)?.content {
        ClipContent::Midi { sequence } => Some(sequence),
        _ => None,
    }
}

/// The parts of `range` that none of `covered` covers, in order.
fn gaps(range: Range, covered: impl Iterator<Item = Range>) -> Vec<Range> {
    let mut covered: Vec<Range> = covered.filter_map(|c| c.intersect(&range)).collect();
    covered.sort_by_key(|c| c.start);
    let mut out = Vec::new();
    let mut at = range.start;
    for c in covered {
        if c.start > at {
            out.push(Range::new(at, c.start));
        }
        at = at.max(c.end);
    }
    if at < range.end {
        out.push(Range::new(at, range.end));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::gaps;
    use crate::io::Range;

    #[test]
    fn the_gaps_are_what_no_clip_covers() {
        let r = Range::new(0, 100);
        assert_eq!(gaps(r, [Range::new(10, 20), Range::new(15, 30), Range::new(90, 200)].into_iter()), [Range::new(0, 10), Range::new(30, 90)]);
        assert_eq!(gaps(r, std::iter::empty()), [r]);
        assert!(gaps(r, [Range::new(-5, 105)].into_iter()).is_empty());
    }
}
