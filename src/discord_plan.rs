//! Decide which lyric lines reach Discord, and when, inside the rate limit.
//!
//! Ported from Statusify's `core_plan.rs`, itself a faithful port of its Python
//! planner: same constants, same beam search, same tie-breaking order, adapted to
//! this app's synced lyrics (whose instrumental breaks are already lines).
//!
//! Statusify is distributed under the MIT License:
//!
//! Copyright (c) 2026 KurepaBoss
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in
//! all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//!
//! Discord accepts 5 SET_ACTIVITY frames per 20 s. A dense verse wants more than
//! that, so frames spent greedily on slow lines early in the window are missing
//! when a fast passage arrives. The synced sheet tells us the future: every
//! publish decision re-plans the next [`PLAN_HORIZON_MS`] of song with a small
//! beam search over (which lines go in each update, when it is sent) under the
//! sliding-window limit, minimising the sung time the presence spends showing the
//! wrong line.
//!
//! Pure: handed the units, the position, the ledger of recent frames and what
//! Discord is showing.

use std::rc::Rc;

use crate::lyrics::{Lyrics, Sync};

/// Sentinel "texts" for the non-lyric presences, so what is on screen can be
/// tracked as one set of strings. They can never collide with a lyric.
pub const TITLE: &str = "\u{0}title";
pub const GAP: &str = "\u{0}gap";

/// What the card's lyric line says between sung lines.
pub const IDLE: &str = "♫";

pub const PLAN_HORIZON_MS: f64 = 30000.0;
/// Cost of each extra line packed into an update, in ms of wrong-line time.
/// Just enough to prefer one line at a time whenever the budget allows.
pub const EXTRA_LINE_COST: f64 = 50.0;
/// Cost of a line never shown at all, on top of the time it spent missing.
pub const MISSED_LINE_COST: f64 = 1000.0;
/// A late or missing instrumental marker / title-only presence matters less
/// than a wrong lyric: the old lyric merely lingers.
pub const GAP_WEIGHT: f64 = 0.5;
pub const TITLE_WEIGHT: f64 = 1.0;
pub const MAX_GROUP: usize = 6;
pub const BEAM: usize = 8;
/// Don't raise the instrumental marker in the gap's last second.
pub const GAP_TAIL_MS: f64 = 1000.0;
const NEG: f64 = -1e18;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Line,
    Gap,
    Title,
    /// An empty lyric line: nothing to publish, whatever shows may stay.
    Blank,
}

/// A stretch of song and what the presence should say during it.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub kind: Kind,
    pub start: i64,
    pub end: i64,
    pub text: String,
    /// The line's index in the sung lines list.
    pub idx: Option<usize>,
}

/// One planned SET_ACTIVITY. `t` is when to send it (lyric-time ms);
/// start..end the stretch of song it is for (past `end` it is pointless).
#[derive(Clone, Debug, PartialEq)]
pub struct Publish {
    pub t: f64,
    pub kind: Kind,
    pub lines: Vec<String>,
    pub start: i64,
    pub end: i64,
    pub first: Option<usize>,
    pub last: Option<usize>,
}

/// A song's synced lyrics cut into planner units, with the sung lines by index.
#[derive(Clone, Debug, PartialEq)]
pub struct LyricsPlan {
    pub units: Vec<Unit>,
    /// The sung lines, by their [`Unit::idx`].
    pub lines: Vec<String>,
}

/// What the presence displays once `p` has been sent.
pub fn shown_for(p: &Publish) -> Vec<String> {
    match p.kind {
        Kind::Line => {
            let mut v = p.lines.clone();
            v.sort();
            v.dedup();
            v
        }
        Kind::Gap => vec![GAP.to_string()],
        _ => vec![TITLE.to_string()],
    }
}

fn unit(kind: Kind, start: i64, end: i64, text: &str, idx: Option<usize>) -> Unit {
    Unit { kind, start, end, text: text.to_string(), idx }
}

/// Cut a song's synced lyrics into units, in order, covering it without overlap:
/// each sung line from its start to the next line's (the last to the song's end);
/// each instrumental break (already a line of its own) as a gap; empty lines as
/// blanks; and title-only wherever there is no lyric. `None` for plain lyrics
/// and for lyrics with nothing to sing.
pub fn from_lyrics(lyrics: &Lyrics, duration_ms: i64) -> Option<LyricsPlan> {
    if lyrics.sync == Sync::None || lyrics.lines.is_empty() {
        return None;
    }
    let dur = duration_ms.max(0);
    let mut lines: Vec<String> = Vec::new();
    let mut units: Vec<Unit> = Vec::with_capacity(lyrics.lines.len() + 2);
    for (i, l) in lyrics.lines.iter().enumerate() {
        let start = i64::from(l.start).max(0);
        let own_end = i64::from(l.start) + i64::from(l.dur);
        let next = lyrics.lines.get(i + 1).map(|n| i64::from(n.start).max(0));
        if l.instrumental {
            let end = if l.dur > 0 { own_end.max(start) } else { next.unwrap_or(dur).max(start) };
            units.push(unit(Kind::Gap, start, end, GAP, None));
            continue;
        }
        let end = next.unwrap_or_else(|| dur.max(own_end).max(start + 5000)).max(start);
        let text = l.text.trim();
        if text.is_empty() {
            units.push(unit(Kind::Blank, start, end, "", None));
        } else {
            let idx = lines.len();
            lines.push(text.to_owned());
            units.push(unit(Kind::Line, start, end, text, Some(idx)));
        }
    }
    // Keep them in order and without overlap: a unit ends where the next starts.
    let mut ordered: Vec<Unit> = Vec::with_capacity(units.len());
    for u in units {
        if let Some(last) = ordered.last_mut()
            && u.start < last.end
        {
            last.end = u.start;
        }
        ordered.push(u);
    }
    ordered.retain(|u| u.end > u.start);
    if lines.is_empty() || ordered.is_empty() {
        return None;
    }
    if ordered[0].start > 0 {
        let first = ordered[0].start;
        ordered.insert(0, unit(Kind::Title, 0, first, TITLE, None));
    }
    if dur > 0 {
        let end = ordered.last().map_or(0, |u| u.end);
        if end < dur {
            ordered.push(unit(Kind::Title, end, dur, TITLE, None));
        }
    }
    Some(LyricsPlan { units: ordered, lines })
}

/// The sung line at `pos` (or [`IDLE`]) and the next sung line, for the card
/// when the planner isn't choosing: paused playback and the settings preview.
pub fn lines_at(plan: &LyricsPlan, pos: f64) -> (String, Option<String>) {
    let i = plan.units.partition_point(|u| (u.start as f64) <= pos);
    let cur = i.checked_sub(1).and_then(|i| plan.units.get(i)).filter(|u| pos < u.end as f64);
    match cur {
        Some(u) if u.kind == Kind::Line => (u.text.clone(), u.idx.and_then(|i| plan.lines.get(i + 1)).cloned()),
        _ => {
            let next = plan
                .units
                .iter()
                .find(|u| u.kind == Kind::Line && (u.start as f64) > pos)
                .and_then(|u| u.idx)
                .and_then(|i| plan.lines.get(i))
                .cloned();
            (IDLE.to_owned(), next)
        }
    }
}

/// The sung line after what `p` publishes, for the artwork's hover text.
pub fn next_line<'a>(plan: &'a LyricsPlan, p: &Publish) -> Option<&'a str> {
    if let Some(last) = p.last {
        return plan.lines.get(last + 1).map(String::as_str);
    }
    plan.units
        .iter()
        .find(|u| u.kind == Kind::Line && u.start >= p.start.max(0))
        .and_then(|u| u.idx)
        .and_then(|i| plan.lines.get(i))
        .map(String::as_str)
}

/// Several lyric lines as one presence status: "a, b" or "a. b".
pub fn join_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for (i, ln) in lines.iter().enumerate() {
        if i > 0 {
            let sep = if out.ends_with(['.', '!', '?', ';', ',']) { " " } else { ", " };
            out.push_str(sep);
        }
        out.push_str(ln);
    }
    out
}

/// Limits for `plan`.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub calls: usize,
    pub window_ms: f64,
    pub max_state: usize,
    pub horizon_ms: f64,
    /// Each further line in an update costs more than the one before, so two
    /// updates of two lines beat one of one and one of three. false: they all
    /// cost the same (the Python planner).
    pub even: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { calls: 5, window_ms: 20000.0, max_state: 128, horizon_ms: PLAN_HORIZON_MS, even: false }
    }
}

struct Node {
    prev: Option<Rc<Node>>,
    ev: Publish,
}

#[derive(Clone)]
struct St {
    cost: f64,
    h: Rc<Vec<f64>>,
    d: Rc<Vec<u32>>, // sorted text ids on screen
    back: Option<Rc<Node>>,
}

type Layer = Vec<(Vec<u32>, Vec<St>)>; // insertion-ordered, like a Python dict

fn intersect(d: &[u32], ahead: &[u32]) -> Vec<u32> {
    d.iter().copied().filter(|x| ahead.binary_search(x).is_ok()).collect()
}

fn le_all(a: &[f64], b: &[f64]) -> bool {
    a.iter().zip(b).all(|(x, y)| x <= y)
}

fn push(layers: &mut [Option<Layer>], ahead: &[Vec<u32>], u: usize, st: St) {
    let key = intersect(&st.d, &ahead[u]);
    let layer = layers[u].get_or_insert_with(Vec::new);
    let Some(pos) = layer.iter().position(|(k, _)| *k == key) else {
        layer.push((key, vec![st]));
        return;
    };
    let lst = &mut layer[pos].1;
    let (c, h) = (st.cost, st.h.clone());
    if lst.iter().any(|o| o.cost <= c && le_all(&o.h, &h)) {
        return;
    }
    lst.retain(|o| !(c <= o.cost && le_all(&h, &o.h)));
    lst.push(st);
    if lst.len() > BEAM {
        lst.sort_by(|a, b| a.cost.partial_cmp(&b.cost).unwrap());
        lst.truncate(BEAM);
    }
}

/// Plan the presence updates for the next `horizon_ms` of song.
///
/// pos_ms      current lyric-time position
/// history_ms  send times of recent frames, same clock (may be < 0)
/// shown       what Discord displays now (texts; TITLE / GAP sentinels)
/// gate_ms     nothing may be sent before this (the track-change settle time)
///
/// Returns Publishes in send order. The caller acts on the first and
/// re-plans after it: the future is only a forecast.
///
/// The search walks the units in order; at each one a state either leaves
/// the display alone or sends an update starting there, packing 1..MAX_GROUP
/// following lines into the 128-character state. An update goes out as soon
/// as its first line starts, or when the oldest of the last `calls` frames
/// leaves the window, whichever is later. States are kept per (next unit,
/// on-screen texts that can still recur); within one, a state that is no
/// costlier and has spent no later frames dominates; at most BEAM survive.
pub fn plan(units: &[Unit], pos_ms: f64, history_ms: &[f64], shown: &[String], gate_ms: f64, lim: Limits) -> Vec<Publish> {
    let mut u0 = 0;
    while u0 < units.len() && (units[u0].end as f64) <= pos_ms {
        u0 += 1;
    }
    let horizon_end = pos_ms + lim.horizon_ms;
    let mut n = u0;
    while n < units.len() && (units[n].start as f64) < horizon_end {
        n += 1;
    }
    if u0 >= n {
        return vec![];
    }

    // Intern the texts so on-screen sets are small sorted id lists.
    let mut names: Vec<&str> = Vec::new();
    let tid: Vec<u32> = units[..n]
        .iter()
        .map(|u| match names.iter().position(|x| *x == u.text) {
            Some(i) => i as u32,
            None => {
                names.push(&u.text);
                (names.len() - 1) as u32
            }
        })
        .collect();
    let start: Vec<f64> = units[..n].iter().map(|u| (u.start as f64).max(pos_ms)).collect();
    let end: Vec<f64> = units[..n].iter().map(|u| u.end as f64).collect();
    let kind: Vec<Kind> = units[..n].iter().map(|u| u.kind).collect();
    let tlen: Vec<i64> = units[..n].iter().map(|u| u.text.chars().count() as i64).collect();
    // join_lines separator in front of line i when it follows line i-1.
    let mut sep = vec![0i64; n];
    for i in 1..n {
        let p = &units[i - 1].text;
        sep[i] = if p.ends_with(['.', '!', '?', ';', ',']) { 1 } else { 2 };
    }
    // Texts still to come from unit i on.
    let mut ahead: Vec<Vec<u32>> = vec![Vec::new(); n + 1];
    for i in (u0..n).rev() {
        let mut a = ahead[i + 1].clone();
        if kind[i] != Kind::Blank
            && let Err(p) = a.binary_search(&tid[i])
        {
            a.insert(p, tid[i]);
        }
        ahead[i] = a;
    }

    let mut hist: Vec<f64> = history_ms.to_vec();
    hist.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let keep = hist.len().saturating_sub(lim.calls);
    let hist = &hist[keep..];
    let mut h0 = vec![NEG; lim.calls - hist.len()];
    h0.extend_from_slice(hist);
    let mut d0: Vec<u32> = shown
        .iter()
        .filter_map(|s| names.iter().position(|x| x == s).map(|i| i as u32))
        .collect();
    d0.sort();
    d0.dedup();

    let mut layers: Vec<Option<Layer>> = (0..=n).map(|_| None).collect();
    layers[u0] = Some(vec![(intersect(&d0, &ahead[u0]), vec![St { cost: 0.0, h: Rc::new(h0), d: Rc::new(d0), back: None }])]);

    for u in u0..n {
        let Some(layer) = layers[u].take() else { continue };
        let (k, su, eu) = (kind[u], start[u], end[u]);
        for (_, lst) in layer {
            for st in lst {
                let on = st.d.binary_search(&tid[u]).is_ok();
                // 1) Leave the display alone through unit u.
                let stay = if k == Kind::Blank || on {
                    0.0
                } else if k == Kind::Line {
                    (eu - su) + MISSED_LINE_COST
                } else if k == Kind::Gap {
                    GAP_WEIGHT * (eu - su).min(8000.0)
                } else {
                    TITLE_WEIGHT * (eu - su)
                };
                push(&mut layers, &ahead, u + 1, St { cost: st.cost + stay, ..st.clone() });
                if k == Kind::Blank {
                    continue;
                }
                // 2) Send an update that starts with unit u. It must still be
                // current when it lands.
                let h = &st.h;
                let t = su.max(h[0] + lim.window_ms).max(h[h.len() - 1]).max(gate_ms);
                if t >= eu - if k == Kind::Gap { GAP_TAIL_MS } else { 0.0 } {
                    continue;
                }
                let mut h2v = h[1..].to_vec();
                h2v.push(t);
                let h2 = Rc::new(h2v);
                if k != Kind::Line {
                    let w = if k == Kind::Gap { GAP_WEIGHT } else { TITLE_WEIGHT };
                    let ev = Publish { t, kind: k, lines: vec![], start: units[u].start, end: units[u].end, first: None, last: None };
                    let d = Rc::new(vec![tid[u]]);
                    let back = Some(Rc::new(Node { prev: st.back.clone(), ev }));
                    push(&mut layers, &ahead, u + 1, St { cost: st.cost + w * (t - su), h: h2, d, back });
                    continue;
                }
                // Only the first line can be late: the rest have not started.
                let late = if on { 0.0 } else { t - su };
                let mut length = -sep[u];
                let mut group: Vec<String> = Vec::new();
                let mut gids: Vec<u32> = Vec::new();
                for b in (u + 1)..=n.min(u + MAX_GROUP) {
                    let j = b - 1;
                    if kind[j] != Kind::Line {
                        break;
                    }
                    length += tlen[j] + sep[j];
                    if length > lim.max_state as i64 {
                        break;
                    }
                    group.push(units[j].text.clone());
                    if let Err(p) = gids.binary_search(&tid[j]) {
                        gids.insert(p, tid[j]);
                    }
                    let ev = Publish {
                        t,
                        kind: Kind::Line,
                        lines: group.clone(),
                        start: units[u].start,
                        end: units[j].end,
                        first: units[u].idx,
                        last: units[j].idx,
                    };
                    let back = Some(Rc::new(Node { prev: st.back.clone(), ev }));
                    let extra = (b - u - 1) as f64;
                    let packed = if lim.even { extra * extra } else { extra };
                    let cost = st.cost + late + EXTRA_LINE_COST * packed;
                    push(&mut layers, &ahead, b, St { cost, h: h2.clone(), d: Rc::new(gids.clone()), back });
                }
            }
        }
    }

    let Some(fin) = layers[n].take() else { return vec![] };
    let mut best: Option<&St> = None;
    for (_, lst) in &fin {
        for st in lst {
            if best.is_none_or(|b| st.cost < b.cost) {
                best = Some(st);
            }
        }
    }
    let mut out = Vec::new();
    let mut node = best.and_then(|b| b.back.clone());
    while let Some(nd) = node {
        out.push(nd.ev.clone());
        node = nd.prev.clone();
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyrics::{Line, Provider};

    fn lyrics(lines: Vec<Line>, sync: Sync) -> Lyrics {
        Lyrics { lines, sync, provider: Provider::LrclibSynced, language: None, songwriters: vec![], unison: None }
    }

    fn sung(start: i32, dur: i32, text: &str) -> Line {
        Line { start, dur, text: text.into(), ..Default::default() }
    }

    fn gap(start: i32, dur: i32) -> Line {
        Line { start, dur, instrumental: true, ..Default::default() }
    }

    #[test]
    fn plain_lyrics_have_no_plan() {
        let l = lyrics(vec![sung(0, 0, "a"), sung(0, 0, "b")], Sync::None);
        assert!(from_lyrics(&l, 60_000).is_none());
    }

    #[test]
    fn units_cover_the_song_in_order() {
        let l = lyrics(vec![gap(0, 2000), sung(2000, 2000, "one"), sung(4000, 1000, "two"), gap(5000, 6000), sung(11_000, 1000, "three")], Sync::Line);
        let plan = from_lyrics(&l, 20_000).unwrap();
        let kinds: Vec<_> = plan.units.iter().map(|u| (u.kind, u.start, u.end)).collect();
        assert_eq!(
            kinds,
            vec![
                (Kind::Gap, 0, 2000),
                (Kind::Line, 2000, 4000),
                (Kind::Line, 4000, 5000),
                (Kind::Gap, 5000, 11_000),
                (Kind::Line, 11_000, 20_000),
            ]
        );
        assert_eq!(plan.lines, vec!["one", "two", "three"]);
        for w in plan.units.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
    }

    #[test]
    fn leading_and_trailing_silence_become_title_units() {
        let l = lyrics(vec![sung(3000, 1000, "one")], Sync::Line);
        let plan = from_lyrics(&l, 10_000).unwrap();
        assert_eq!(plan.units[0].kind, Kind::Title);
        assert_eq!((plan.units[0].start, plan.units[0].end), (0, 3000));
        assert_eq!((plan.units[1].kind, plan.units[1].start, plan.units[1].end), (Kind::Line, 3000, 10_000));
    }

    #[test]
    fn lines_at_and_next_line_follow_the_units() {
        let l = lyrics(vec![sung(3000, 1000, "one"), sung(5000, 1000, "two")], Sync::Line);
        let plan = from_lyrics(&l, 10_000).unwrap();
        assert_eq!(lines_at(&plan, 1000.0), (IDLE.to_owned(), Some("one".to_owned())));
        assert_eq!(lines_at(&plan, 3500.0), ("one".to_owned(), Some("two".to_owned())));
        assert_eq!(lines_at(&plan, 5500.0), ("two".to_owned(), None));
        let ev = Publish { t: 3000.0, kind: Kind::Title, lines: vec![], start: 0, end: 3000, first: None, last: None };
        assert_eq!(next_line(&plan, &ev), Some("one"));
        let ev = Publish { t: 3000.0, kind: Kind::Line, lines: vec!["one".into()], start: 3000, end: 5000, first: Some(0), last: Some(0) };
        assert_eq!(next_line(&plan, &ev), Some("two"));
    }

    #[test]
    fn join_lines_punctuates() {
        assert_eq!(join_lines(&["one".into(), "two".into(), "three.".into(), "four".into()]), "one, two, three. four");
    }

    #[test]
    fn planner_respects_the_window() {
        // 40 one-second lines, more than the limit can publish one by one.
        let lines: Vec<Line> = (0..40).map(|i| sung(i * 1000, 1000, &format!("line {i}"))).collect();
        let l = lyrics(lines, Sync::Line);
        let sheet = from_lyrics(&l, 40_000).unwrap();
        let lim = Limits { even: true, ..Default::default() };
        let (mut pos, mut sent, mut shown): (f64, Vec<f64>, Vec<String>) = (0.0, vec![], vec![]);
        let mut upcoming: Option<Vec<Publish>> = None;
        let mut checked = 0;
        while pos < 45_000.0 {
            if upcoming.is_none() {
                let hist: Vec<f64> = sent.to_vec();
                upcoming = Some(plan(&sheet.units, pos, &hist, &shown, pos, lim));
            }
            let Some(ev) = upcoming.as_ref().and_then(|u| u.first()).cloned() else {
                pos += 100.0;
                continue;
            };
            if pos >= ev.end as f64 {
                upcoming = None;
                pos += 100.0;
                continue;
            }
            if pos >= ev.t {
                // Within any 20 s window, at most 5 frames.
                let in_window = sent.iter().filter(|&&t| t > pos - 20_000.0 + 1e-9).count();
                assert!(in_window < 5, "sent {in_window} frames in the 20 s before {pos}");
                assert!(ev.lines.iter().all(|s| !s.is_empty()));
                sent.push(pos);
                shown = shown_for(&ev);
                upcoming = None;
                checked += 1;
            }
            pos += 100.0;
        }
        assert!(checked >= 6, "only {checked} frames planned");
        assert!(checked <= 15, "{checked} frames in 45 s?");
        // Packing several lines into one state keeps each within 128 characters.
        assert!(shown.iter().all(|s| s.chars().count() <= 128));
    }
}
