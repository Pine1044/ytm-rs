//! Discord Rich Presence: "Listening to <song>" with cover art and a progress bar, laid
//! out as the listener sets it in Settings › Connections; with synced lyrics, the line
//! being sung (see [`crate::discord_plan`] for how they fit Discord's rate limit).
//!
//! A worker thread owns the IPC pipe so a missing or restarting Discord never blocks the
//! UI. The UI sends the wanted state whenever it changes; the worker keeps the rate-limit
//! ledger, schedules lyric updates on its own while the song plays (the window may be
//! hidden then) and reconnects every 15 s while Discord is closed.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use discord_rich_presence::activity::{Activity, ActivityType, Assets, Button, StatusDisplayType, Timestamps};
use discord_rich_presence::{DiscordIpc, DiscordIpcClient};
use serde::{Deserialize, Serialize};

use crate::discord_plan::{self, Kind, Limits, LyricsPlan, Publish};

/// Application ID from the Discord Developer Portal. Its name is what Discord shows
/// as "Listening to <name>" in the profile card.
const CLIENT_ID: &str = "1521756469433991299";

/// That application's name, unless the listener gives another.
pub const APP_NAME: &str = "Youtube Music";

/// The app's icon, from its website: the example song's artwork in Settings' preview.
pub const ICON: &str = "https://aerimusic.app/icon-192.png";

const RETRY: Duration = Duration::from_secs(15);

/// Discord accepts this many activity frames per window.
const RATE_CALLS: usize = 5;
const RATE_WINDOW: Duration = Duration::from_secs(20);
const RATE_WINDOW_MS: f64 = 20_000.0;
/// How far the song clock may drift from the plan before it counts as a seek.
const SEEK_MS: f64 = 1500.0;
/// A new track, or a resume, waits this long before its first lyric frame so bursts settle.
const SETTLE: Duration = Duration::from_millis(400);

/// What a line of the card shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Show {
    Title,
    Artist,
    Album,
    Nothing,
}

impl Show {
    pub const ALL: [Self; 4] = [Self::Title, Self::Artist, Self::Album, Self::Nothing];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => crate::tr!("discord-song-title"),
            Self::Artist => crate::tr!("ui-artist"),
            Self::Album => crate::tr!("ui-album"),
            Self::Nothing => crate::tr!("ui-none"),
        }
    }
}

/// What the member list shows after "Listening to".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Name,
    #[default]
    Line1,
    Line2,
    /// Lines 1 and 2 together. Discord's member list has room for one field, so they
    /// are sent as "Line 1 - Line 2".
    Both,
}

impl Status {
    pub const ALL: [Self; 4] = [Self::Name, Self::Line1, Self::Line2, Self::Both];
}

/// What the small picture on the artwork's corner shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeShows {
    #[default]
    Nothing,
    Artist,
    /// The icon picked in Settings › Appearance › App icon.
    AppIcon,
}

impl BadgeShows {
    pub const ALL: [Self; 3] = [Self::Nothing, Self::Artist, Self::AppIcon];

    pub fn label(self) -> &'static str {
        match self {
            Self::Nothing => crate::tr!("ui-none"),
            Self::Artist => crate::tr!("discord-artist-photo"),
            Self::AppIcon => crate::tr!("settings-app-icon"),
        }
    }
}

/// Also reads the on/off switch it was before, which showed the app's icon.
impl<'de> Deserialize<'de> for BadgeShows {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Switch(bool),
            Kind(String),
        }
        Ok(match Saved::deserialize(d)? {
            Saved::Switch(on) => if on { Self::AppIcon } else { Self::Nothing },
            Saved::Kind(k) => match k.as_str() {
                "artist" => Self::Artist,
                "app_icon" => Self::AppIcon,
                _ => Self::Nothing,
            },
        })
    }
}

/// A YouTube Music page a button or the artwork opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Page {
    None,
    Song,
    Artist,
    Album,
    /// The Listen together room, while there is one.
    Jam,
}

impl Page {
    pub const ALL: [Self; 5] = [Self::None, Self::Song, Self::Artist, Self::Album, Self::Jam];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => crate::tr!("ui-none"),
            Self::Song => crate::tr!("ui-song"),
            Self::Artist => crate::tr!("ui-artist"),
            Self::Album => crate::tr!("ui-album"),
            Self::Jam => crate::tr!("nav-listen-together"),
        }
    }

    fn button(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Song => crate::tr!("discord-listen-on-youtube"),
            Self::Artist => crate::tr!("discord-view-artist"),
            Self::Album => crate::tr!("discord-view-album"),
            Self::Jam => crate::tr!("nav-listen-together"),
        }
    }
}

/// How the card looks: Settings › Connections › Discord.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub when_paused: bool,
    pub hide_details: bool,
    /// Put the line being sung on the card, with the song and artist above it and
    /// the next line on the artwork. Needs synced lyrics for the song.
    pub lyrics: bool,
    /// Replaces [`APP_NAME`]; empty keeps it.
    pub app_name: String,
    pub status: Status,
    pub lines: [Show; 3],
    pub art: bool,
    pub badge: BadgeShows,
    pub progress: bool,
    /// Lines 1 and 2 open what they show.
    pub links: [bool; 2],
    pub art_link: bool,
    /// The buttons below the card, which only others see.
    pub show_buttons: bool,
    pub buttons: [Page; 2],
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            when_paused: false,
            hide_details: false,
            lyrics: true,
            app_name: String::new(),
            status: Status::Line1,
            lines: [Show::Title, Show::Artist, Show::Album],
            art: true,
            badge: BadgeShows::Nothing,
            progress: true,
            links: [true, false],
            art_link: false,
            show_buttons: true,
            buttons: [Page::Song, Page::None],
        }
    }
}

/// The song as Discord gets to know it.
#[derive(Clone, Debug, PartialEq)]
pub struct Presence {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: Option<String>,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub art: Option<String>,
    /// The artist's picture, for the badge on the artwork.
    pub artist_pic: Option<Badge>,
    /// The app icon picked in Settings (`appicon`), for the badge.
    pub app_icon: &'static str,
    /// Unix ms when the song (virtually) started, so Discord draws elapsed time.
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub paused: bool,
    /// The share link of the Listen together room we're in.
    pub jam: Option<String>,
}

impl Presence {
    fn url(&self, page: Page) -> Option<String> {
        match page {
            Page::None => None,
            Page::Song => Some(format!("https://music.youtube.com/watch?v={}", self.video_id)),
            Page::Artist => self.artist_id.as_ref().map(|id| format!("https://music.youtube.com/channel/{id}")),
            Page::Album => self.album_id.as_ref().map(|id| format!("https://music.youtube.com/browse/{id}")),
            Page::Jam => self.jam.clone(),
        }
    }

    /// What a line shows, and the page it opens when it's a link.
    fn line(&self, show: Show, link: bool) -> Option<Line> {
        let (text, page) = match show {
            Show::Title => (Some(&self.title), Page::Song),
            Show::Artist => (Some(&self.artist), Page::Artist),
            Show::Album => (self.album.as_ref(), Page::Album),
            Show::Nothing => (None, Page::None),
        };
        let text = text.filter(|t| !t.trim().is_empty())?.clone();
        Some(Line { text, url: link.then(|| self.url(page)).flatten() })
    }
}

/// A small picture, and the name it shows when hovered.
#[derive(Clone, Debug, PartialEq)]
pub struct Badge {
    pub name: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub url: Option<String>,
}

/// The card as Discord draws it, from a song and the listener's settings. Settings'
/// preview draws the same thing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Card {
    pub name: Option<String>,
    pub status: Status,
    /// The third is the artwork's hover text, so it needs the artwork.
    pub lines: [Option<Line>; 3],
    pub art: Option<String>,
    pub art_url: Option<String>,
    /// The small picture in the artwork's corner.
    pub badge: Option<Badge>,
    /// Start and end, Unix ms.
    pub times: Option<(i64, Option<i64>)>,
    pub buttons: Vec<(&'static str, String)>,
}

impl Card {
    pub fn new(p: &Presence, prefs: &Prefs) -> Self {
        let name = Some(prefs.app_name.trim()).filter(|n| !n.is_empty()).map(str::to_owned);
        if prefs.hide_details {
            return Self { name, status: Status::Name, ..Default::default() };
        }
        // Discord drops artwork with a longer address.
        let art = p.art.clone().filter(|u| prefs.art && u.len() <= 256);
        let mut lines = [
            p.line(prefs.lines[0], prefs.links[0]),
            p.line(prefs.lines[1], prefs.links[1]),
            art.as_ref().and_then(|_| p.line(prefs.lines[2], false)),
        ];
        // A status line with nothing on it falls back to the app's name, as Discord does.
        let status = match prefs.status {
            Status::Line1 if lines[0].is_none() => Status::Name,
            Status::Line2 if lines[1].is_none() => Status::Name,
            Status::Both => match (lines[0].is_some(), lines[1].is_some()) {
                (true, true) => Status::Both,
                (true, false) => Status::Line1,
                (false, true) => Status::Line2,
                (false, false) => Status::Name,
            },
            s => s,
        };
        // Discord's member list shows one field, so Both puts the two lines in the first.
        if status == Status::Both {
            let [first, second, _] = &mut lines;
            if let (Some(first), Some(second)) = (first, second) {
                first.text = format!("{} - {}", first.text, second.text);
            }
        }
        let art_url = art.as_ref().filter(|_| prefs.art_link).and_then(|_| p.url(Page::Album).or_else(|| p.url(Page::Song)));
        let badge = match prefs.badge {
            BadgeShows::Nothing => None,
            BadgeShows::Artist => p.artist_pic.clone(),
            BadgeShows::AppIcon => Some(Badge { name: name.clone().unwrap_or_else(|| APP_NAME.to_owned()), url: crate::appicon::get(p.app_icon).badge_url() }),
        }
        .filter(|b| art.is_some() && b.url.len() <= 256);
        let mut buttons: Vec<(&'static str, String)> = Vec::new();
        for page in prefs.buttons.into_iter().filter(|_| prefs.show_buttons) {
            if let Some(url) = p.url(page).filter(|u| buttons.iter().all(|(_, b)| b != u)) {
                buttons.push((page.button(), url));
            }
        }
        Self {
            name,
            status,
            lines,
            badge,
            art,
            art_url,
            times: (prefs.progress && !p.paused).then_some((p.start_ms, p.end_ms)),
            buttons,
        }
    }

    /// The card with lyrics: song and artist on the first line, the line being sung on
    /// the second, and the next line as the artwork's hover text (when there's artwork).
    /// Artwork, badge, buttons and the timer are kept as the listener set them.
    pub fn lyrics(p: &Presence, prefs: &Prefs, state: &str, next: Option<&str>) -> Self {
        let name = Some(prefs.app_name.trim()).filter(|n| !n.is_empty()).map(str::to_owned);
        if prefs.hide_details {
            return Self { name, status: Status::Name, ..Default::default() };
        }
        // Discord drops artwork with a longer address.
        let art = p.art.clone().filter(|u| prefs.art && u.len() <= 256);
        let title = p.title.trim();
        let artist = p.artist.trim();
        let label = if artist.is_empty() { title.to_owned() } else if title.is_empty() { artist.to_owned() } else { format!("{title} — {artist}") };
        let lines = [
            Some(Line { text: label, url: prefs.links[0].then(|| p.url(Page::Song)).flatten() }),
            Some(Line { text: state.to_owned(), url: None }),
            art.as_ref().and_then(|_| next.filter(|n| !n.trim().is_empty()).map(|n| Line { text: n.to_owned(), url: None })),
        ];
        let art_url = art.as_ref().filter(|_| prefs.art_link).and_then(|_| p.url(Page::Album).or_else(|| p.url(Page::Song)));
        let badge = match prefs.badge {
            BadgeShows::Nothing => None,
            BadgeShows::Artist => p.artist_pic.clone(),
            BadgeShows::AppIcon => Some(Badge { name: name.clone().unwrap_or_else(|| APP_NAME.to_owned()), url: crate::appicon::get(p.app_icon).badge_url() }),
        }
        .filter(|b| art.is_some() && b.url.len() <= 256);
        let mut buttons: Vec<(&'static str, String)> = Vec::new();
        for page in prefs.buttons.into_iter().filter(|_| prefs.show_buttons) {
            if let Some(url) = p.url(page).filter(|u| buttons.iter().all(|(_, b)| b != u)) {
                buttons.push((page.button(), url));
            }
        }
        Self {
            name,
            // Discord shows the first line as "Listening to <line>" in the member list.
            status: Status::Line1,
            lines,
            badge,
            art,
            art_url,
            times: (prefs.progress && !p.paused).then_some((p.start_ms, p.end_ms)),
            buttons,
        }
    }

    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or(APP_NAME)
    }

    /// Whether Discord already shows `other`. The clock moves on while a song plays, so
    /// only a jump of 2 s or more is a real seek.
    pub fn same(&self, other: &Self) -> bool {
        let Self { name, status, lines, art, art_url, badge, times, buttons } = self;
        let near = |a: i64, b: i64| (a - b).abs() < 2000;
        let near_end = |a: Option<i64>, b: Option<i64>| match (a, b) {
            (Some(a), Some(b)) => near(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let times = match (*times, other.times) {
            (Some((a, x)), Some((b, y))) => near(a, b) && near_end(x, y),
            (a, b) => a.is_none() && b.is_none(),
        };
        times
            && *name == other.name
            && *status == other.status
            && *lines == other.lines
            && *art == other.art
            && *art_url == other.art_url
            && *badge == other.badge
            && *buttons == other.buttons
    }

    /// The member list's "Listening to …": the line picked in Settings, or both lines
    /// together. Discord shows one field there, so this is exactly what it gets.
    pub fn status_text(&self) -> &str {
        let line = |i: usize| self.lines[i].as_ref().map(|l| l.text.as_str());
        match self.status {
            Status::Name => None,
            Status::Line1 | Status::Both => line(0),
            Status::Line2 => line(1),
        }
        .unwrap_or(self.name())
    }
}

/// What the UI last saw, sent whenever it changes: what's playing, how the card
/// looks, and for synced lyrics the planner's plan and the lyric clock.
#[derive(Clone, Debug)]
pub struct Desired {
    pub presence: Presence,
    pub prefs: Prefs,
    /// The chosen synced lyrics cut for the planner; `None` for plain lyrics, none
    /// found, or lyrics switched off.
    pub lyrics: Option<Arc<LyricsPlan>>,
    /// Lyric-clock position in ms (after output latency and the listener's offset)
    /// when this state was made.
    pub lyric_ms: f64,
    pub playing: bool,
    /// Song ms per real ms (playback speed).
    pub speed: f64,
}

impl Desired {
    /// Whether Discord would already show `other`, once `other` has been on its way
    /// for `age`. The lyric clock is expected to move while playing; a jump is a seek
    /// or a stall the worker has to hear about.
    pub fn same(&self, other: &Self, age: Duration) -> bool {
        let near = |a: i64, b: i64| (a - b).abs() < 2000;
        let near_end = |a: Option<i64>, b: Option<i64>| match (a, b) {
            (Some(a), Some(b)) => near(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let (p, q) = (&self.presence, &other.presence);
        let same_presence = p.video_id == q.video_id
            && p.title == q.title
            && p.artist == q.artist
            && p.artist_id == q.artist_id
            && p.album == q.album
            && p.album_id == q.album_id
            && p.art == q.art
            && p.artist_pic == q.artist_pic
            && p.app_icon == q.app_icon
            && p.paused == q.paused
            && p.jam == q.jam
            && near(p.start_ms, q.start_ms)
            && near_end(p.end_ms, q.end_ms);
        if !same_presence || self.prefs != other.prefs || self.playing != other.playing || (self.speed - other.speed).abs() > 1e-3 {
            return false;
        }
        let same_lyrics = match (&self.lyrics, &other.lyrics) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        if !same_lyrics {
            return false;
        }
        let moved = if other.playing { age.as_secs_f64() * 1000.0 * other.speed } else { 0.0 };
        (self.lyric_ms - (other.lyric_ms + moved)).abs() < 1000.0
    }
}

pub struct Discord {
    tx: Sender<Option<Desired>>,
}

impl Discord {
    pub fn spawn() -> Option<Self> {
        let id = std::env::var("YTM_DISCORD_ID").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| CLIENT_ID.to_owned());
        let (tx, rx) = crossbeam_channel::unbounded();
        std::thread::Builder::new().name("discord".into()).spawn(move || run(&id, rx)).ok()?;
        Some(Self { tx })
    }

    /// `None` clears the status (stopped / switched off).
    pub fn set(&self, want: Option<Desired>) {
        let _ = self.tx.send(want);
    }
}

/// A frame the worker is about to send to Discord.
enum Action {
    Clear,
    Show { card: Box<Card>, planned: Option<Vec<String>> },
}

#[derive(Default)]
struct Worker {
    want: Option<Desired>,
    /// When `want` arrived, on the worker's clock; the lyric position runs from here.
    anchor: Option<Instant>,
    /// Texts the planner believes Discord shows (its TITLE / GAP sentinels included).
    shown: Vec<String>,
    upcoming: Option<Vec<Publish>>,
    /// Lyric-time position when `upcoming` was planned.
    plan_at: Option<f64>,
    /// Discord is showing a presence from us.
    on: bool,
    /// The last card sent, for the cards that don't come from the planner.
    last: Option<Card>,
    /// Recent activity frames, real time: Discord's 5-per-20-s ledger. Survives a reconnect.
    rl: VecDeque<Instant>,
    /// A new track's (or resume's) first lyric frame waits for the card to settle.
    gate: Option<Instant>,
    /// When the worker next has work to do on its own, if ever.
    wake: Option<Instant>,
}

impl Worker {
    fn update(&mut self, msg: Option<Desired>, now: Instant) {
        let prev = self.want.take();
        let prev_anchor = self.anchor.take();
        let Some(new) = msg else {
            self.want = None;
            self.upcoming = None;
            self.plan_at = None;
            self.last = None;
            self.shown.clear();
            return;
        };
        let Some(prev) = prev else {
            self.shown.clear();
            self.upcoming = None;
            self.plan_at = None;
            self.last = None;
            self.gate = Some(now + SETTLE);
            self.want = Some(new);
            self.anchor = Some(now);
            return;
        };
        let speed = |d: &Desired| d.speed.max(0.1);
        let before = prev.lyric_ms
            + if prev.playing { now.saturating_duration_since(prev_anchor.unwrap_or(now)).as_secs_f64() * 1000.0 * speed(&prev) } else { 0.0 };
        let same_track = prev.presence.video_id == new.presence.video_id;
        let same_lyrics = match (&prev.lyrics, &new.lyrics) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        if !same_track {
            // A new track: the planner starts over and the first frame waits a beat.
            self.shown.clear();
            self.upcoming = None;
            self.plan_at = None;
            self.last = None;
            self.gate = Some(now + SETTLE);
        } else if !same_lyrics || prev.prefs != new.prefs {
            // Lyrics arrived, changed or were switched, or the card's look changed:
            // plan and publish afresh with what's there now.
            self.shown.clear();
            self.upcoming = None;
            self.plan_at = None;
            self.last = None;
        } else if prev.playing && !new.playing {
            // Paused: freeze on the line that is up.
            self.upcoming = None;
            self.plan_at = None;
        } else if !prev.playing && new.playing {
            // Resumed: the paused card has no timer, so publish afresh.
            self.shown.clear();
            self.upcoming = None;
            self.plan_at = None;
            self.last = None;
            self.gate = Some(now + SETTLE);
        } else if new.playing && ((new.lyric_ms - before).abs() > SEEK_MS || (new.speed - prev.speed).abs() > 1e-3) {
            // Seek, stall or a speed change: plan from the new place.
            self.upcoming = None;
            self.plan_at = None;
        }
        self.want = Some(new);
        self.anchor = Some(now);
    }

    fn pos(&self, now: Instant) -> Option<f64> {
        let d = self.want.as_ref()?;
        let anchor = self.anchor?;
        Some(d.lyric_ms + if d.playing { now.saturating_duration_since(anchor).as_secs_f64() * 1000.0 * d.speed.max(0.1) } else { 0.0 })
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&t) = self.rl.front() {
            if now.saturating_duration_since(t) >= RATE_WINDOW {
                self.rl.pop_front();
            } else {
                break;
            }
        }
    }

    fn avail(&mut self, now: Instant) -> bool {
        self.prune(now);
        self.rl.len() < RATE_CALLS
    }

    /// A card that waits only for a free rate-limit slot.
    fn due(&mut self, now: Instant, card: Card, planned: Option<Vec<String>>) -> Option<Action> {
        if !self.avail(now) {
            self.wake = self.rl.front().map(|&t| t + RATE_WINDOW);
            return None;
        }
        Some(Action::Show { card: Box::new(card), planned })
    }

    fn tick(&mut self, now: Instant) -> Option<Action> {
        self.wake = None;
        let Some(d) = self.want.clone() else {
            return self.on.then_some(Action::Clear);
        };
        // Paused and not kept on the profile: clear what's up, then stay quiet.
        if !d.playing && !d.prefs.when_paused {
            return self.on.then_some(Action::Clear);
        }
        let pos = self.pos(now).unwrap_or(d.lyric_ms);
        if let Some(gate) = self.gate {
            if now < gate {
                // A new track (or a resume): let a burst of skips settle first.
                self.wake = Some(gate);
                return None;
            }
            self.gate = None;
        }
        if !d.prefs.lyrics || d.prefs.hide_details || d.lyrics.is_none() {
            let card = Card::new(&d.presence, &d.prefs);
            if self.on && self.last.as_ref().is_some_and(|c| c.same(&card)) {
                return None;
            }
            return self.due(now, card, None);
        }
        let plan = d.lyrics.as_ref().expect("checked above");
        if !d.playing {
            let (state, next) = discord_plan::lines_at(plan, pos);
            let card = Card::lyrics(&d.presence, &d.prefs, &state, next.as_deref());
            if self.on && self.last.as_ref().is_some_and(|c| c.same(&card)) {
                return None;
            }
            return self.due(now, card, None);
        }
        let speed = d.speed.max(0.1);
        let lim = Limits {
            calls: RATE_CALLS,
            window_ms: RATE_WINDOW_MS * speed,
            max_state: 128,
            horizon_ms: discord_plan::PLAN_HORIZON_MS * speed,
            even: true,
        };
        if self.upcoming.is_none() || self.plan_at.is_none_or(|at| pos >= at + lim.horizon_ms / 2.0) {
            let hist: Vec<f64> = self.rl.iter().map(|&t| pos - now.saturating_duration_since(t).as_secs_f64() * 1000.0 * speed).collect();
            self.upcoming = Some(discord_plan::plan(&plan.units, pos, &hist, &self.shown, pos, lim));
            self.plan_at = Some(pos);
        }
        let Some(ev) = self.upcoming.as_ref().and_then(|v| v.first()).cloned() else {
            // Nothing to change within the horizon: look again once it has moved on.
            let left = (self.plan_at.unwrap_or(pos) + lim.horizon_ms / 2.0 - pos).max(0.0) / (1000.0 * speed);
            self.wake = Some(now + Duration::from_secs_f64(left) + Duration::from_millis(2));
            return None;
        };
        if pos >= ev.end as f64 {
            self.upcoming = None; // overtaken (a stall, a late tick): plan again
            self.wake = Some(now);
            return None;
        }
        if pos < ev.t {
            // The line is not on Discord yet and the budget says wait.
            let secs = (ev.t - pos) / (1000.0 * speed);
            self.wake = Some(now + Duration::from_secs_f64(secs.max(0.001)));
            return None;
        }
        if !self.avail(now) {
            self.wake = self.rl.front().map(|&t| t + RATE_WINDOW);
            return None;
        }
        let state = if ev.kind == Kind::Line { discord_plan::join_lines(&ev.lines) } else { discord_plan::IDLE.to_owned() };
        let next = discord_plan::next_line(plan, &ev);
        let card = Card::lyrics(&d.presence, &d.prefs, &state, next);
        Some(Action::Show { card: Box::new(card), planned: Some(discord_plan::shown_for(&ev)) })
    }

    fn commit(&mut self, action: &Action, now: Instant) {
        match action {
            Action::Clear => {
                self.on = false;
                self.last = None;
                self.shown.clear();
                self.upcoming = None;
                self.plan_at = None;
            }
            Action::Show { card, planned } => {
                self.on = true;
                self.last = Some(card.as_ref().clone());
                self.rl.push_back(now);
                self.prune(now);
                match planned {
                    Some(shown) => {
                        self.shown = shown.clone();
                        self.upcoming = None;
                        let at = self.pos(now);
                        self.plan_at = at;
                    }
                    None => {
                        self.shown.clear();
                        self.upcoming = None;
                        self.plan_at = None;
                    }
                }
            }
        }
    }

    /// The connection dropped: nothing is known to be shown any more.
    fn reset(&mut self) {
        self.on = false;
        self.last = None;
        self.shown.clear();
        self.upcoming = None;
        self.plan_at = None;
    }
}

fn run(id: &str, rx: Receiver<Option<Desired>>) {
    let mut client: Option<DiscordIpcClient> = None;
    let mut next_try = Instant::now();
    let mut w = Worker::default();
    loop {
        // Take everything that arrived, in order, then see what's due.
        loop {
            match rx.try_recv() {
                Ok(msg) => w.update(msg, Instant::now()),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if let Some(mut c) = client {
                        let _ = c.close();
                    }
                    return;
                }
            }
        }
        if let Some(action) = w.tick(Instant::now()) {
            if client.is_none() {
                let now = Instant::now();
                if now < next_try {
                    // Still backing off from a failed connection: wait, unless the UI changes state.
                    if let Ok(msg) = rx.recv_timeout(next_try - now) {
                        w.update(msg, Instant::now());
                    }
                    continue;
                }
                let mut c = DiscordIpcClient::new(id);
                match c.connect() {
                    Ok(()) => {
                        log::info!("discord: connected");
                        client = Some(c);
                    }
                    Err(_) => {
                        next_try = Instant::now() + RETRY;
                        continue;
                    }
                }
            }
            let c = client.as_mut().expect("connected above");
            let res = match &action {
                Action::Clear => c.clear_activity(),
                Action::Show { card, .. } => c.set_activity(activity(card)),
            };
            // Read Discord's reply: it reports rejected payloads there, and leaving
            // replies unread would fill the pipe over a long session.
            let res = res.and_then(|()| c.recv());
            match res {
                Ok((_, reply)) => {
                    if reply["evt"] == "ERROR" {
                        log::warn!("discord rejected activity: {}", reply["data"]);
                    } else {
                        log::debug!("discord: activity set: {}", reply["data"]);
                    }
                    w.commit(&action, Instant::now());
                }
                Err(e) => {
                    log::warn!("discord: {e}; reconnecting");
                    let _ = c.close();
                    client = None;
                    next_try = Instant::now() + RETRY;
                    w.reset();
                }
            }
            continue;
        }
        // Nothing to send now: sleep until the next deadline or a state change.
        match w.wake {
            Some(at) => {
                let wait = at.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(msg) => w.update(msg, Instant::now()),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        if let Some(mut c) = client {
                            let _ = c.close();
                        }
                        return;
                    }
                }
            }
            None => match rx.recv() {
                Ok(msg) => w.update(msg, Instant::now()),
                Err(_) => {
                    if let Some(mut c) = client {
                        let _ = c.close();
                    }
                    return;
                }
            },
        }
    }
}

fn activity(c: &Card) -> Activity<'_> {
    let mut a = Activity::new().activity_type(ActivityType::Listening).status_display_type(match c.status {
        Status::Name => StatusDisplayType::Name,
        Status::Line1 | Status::Both => StatusDisplayType::Details,
        Status::Line2 => StatusDisplayType::State,
    });
    if let Some(name) = &c.name {
        a = a.name(field(name));
    }
    if let Some(l) = &c.lines[0] {
        a = a.details(field(&l.text));
        if let Some(u) = &l.url {
            a = a.details_url(u.as_str());
        }
    }
    if let Some(l) = &c.lines[1] {
        a = a.state(field(&l.text));
        if let Some(u) = &l.url {
            a = a.state_url(u.as_str());
        }
    }
    if let Some(art) = &c.art {
        let mut assets = Assets::new().large_image(art.as_str());
        if let Some(l) = &c.lines[2] {
            assets = assets.large_text(field(&l.text));
        }
        if let Some(u) = &c.art_url {
            assets = assets.large_url(u.as_str());
        }
        if let Some(b) = &c.badge {
            assets = assets.small_image(b.url.as_str()).small_text(field(&b.name));
        }
        a = a.assets(assets);
    }
    if let Some((start, end)) = c.times {
        let mut ts = Timestamps::new().start(start);
        if let Some(end) = end {
            ts = ts.end(end);
        }
        a = a.timestamps(ts);
    }
    a.buttons(c.buttons.iter().map(|(label, url)| Button::new(*label, url.as_str())).collect())
}

/// Discord rejects text fields shorter than 2 or longer than 128 characters.
fn field(s: &str) -> String {
    let mut out: String = s.chars().take(128).collect();
    while out.chars().count() < 2 {
        out.push('\u{2800}');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Presence {
        Presence {
            video_id: "v1".into(),
            title: "Believer".into(),
            artist: "Imagine Dragons".into(),
            artist_id: Some("UC1".into()),
            album: Some("Evolve".into()),
            album_id: None,
            art: Some("https://img/1".into()),
            artist_pic: Some(Badge { name: "Imagine Dragons".into(), url: "https://img/a".into() }),
            app_icon: "vinyl",
            start_ms: 1000,
            end_ms: Some(200_000),
            paused: false,
            jam: None,
        }
    }

    const SONG_URL: &str = "https://music.youtube.com/watch?v=v1";
    const ARTIST_URL: &str = "https://music.youtube.com/channel/UC1";

    #[test]
    fn defaults_keep_the_old_card() {
        let c = Card::new(&song(), &Prefs::default());
        assert_eq!(c.lines[0], Some(Line { text: "Believer".into(), url: Some(SONG_URL.into()) }));
        assert_eq!(c.lines[1], Some(Line { text: "Imagine Dragons".into(), url: None }));
        assert_eq!(c.lines[2].as_ref().map(|l| l.text.as_str()), Some("Evolve"));
        assert_eq!(c.times, Some((1000, Some(200_000))));
        assert_eq!(c.buttons, vec![("Listen on YouTube Music", SONG_URL.to_owned())]);
        assert_eq!(c.status_text(), "Believer");
        assert_eq!(c.name(), APP_NAME);
    }

    #[test]
    fn member_list_shows_only_the_chosen_line() {
        let prefs = Prefs { status: Status::Line2, ..Prefs::default() };
        assert_eq!(Card::new(&song(), &prefs).status_text(), "Imagine Dragons");
    }

    #[test]
    fn both_lines_go_out_as_one_field() {
        let prefs = Prefs { status: Status::Both, ..Prefs::default() };
        let c = Card::new(&song(), &prefs);
        assert_eq!(c.status, Status::Both);
        assert_eq!(c.lines[0].as_ref().map(|l| l.text.as_str()), Some("Believer - Imagine Dragons"));
        assert_eq!(c.lines[0].as_ref().and_then(|l| l.url.as_deref()), Some(SONG_URL));
        assert_eq!(c.lines[1].as_ref().map(|l| l.text.as_str()), Some("Imagine Dragons"));
        let a = serde_json::to_value(activity(&c)).unwrap();
        assert_eq!(a["details"], "Believer - Imagine Dragons");
        assert_eq!(a["state"], "Imagine Dragons");
        assert_eq!(a["status_display_type"], 2);
    }

    #[test]
    fn both_lines_fall_back_to_the_line_that_is_there() {
        let prefs = |lines: [Show; 3]| Prefs { status: Status::Both, lines, ..Prefs::default() };
        let c = Card::new(&song(), &prefs([Show::Title, Show::Nothing, Show::Album]));
        assert_eq!((c.status, c.status_text()), (Status::Line1, "Believer"));
        let c = Card::new(&song(), &prefs([Show::Nothing, Show::Artist, Show::Album]));
        assert_eq!((c.status, c.status_text()), (Status::Line2, "Imagine Dragons"));
        let c = Card::new(&song(), &prefs([Show::Nothing, Show::Nothing, Show::Album]));
        assert_eq!((c.status, c.status_text()), (Status::Name, APP_NAME));
    }

    #[test]
    fn both_lines_fit_discords_limit() {
        let long = "x".repeat(100);
        let p = Presence { title: long.clone(), artist: long, ..song() };
        let prefs = Prefs { status: Status::Both, ..Prefs::default() };
        let a = serde_json::to_value(activity(&Card::new(&p, &prefs))).unwrap();
        assert_eq!(a["details"].as_str().unwrap().chars().count(), 128);
    }

    #[test]
    fn both_lines_setting_is_saved() {
        let prefs = Prefs { status: Status::Both, ..Prefs::default() };
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains(r#""status":"both""#), "{json}");
        assert_eq!(serde_json::from_str::<Prefs>(&json).unwrap(), prefs);
    }

    #[test]
    fn hidden_details_leave_only_the_name() {
        let prefs = Prefs { hide_details: true, app_name: " Music ".into(), ..Prefs::default() };
        let c = Card::new(&song(), &prefs);
        assert_eq!(c, Card { name: Some("Music".into()), status: Status::Name, ..Default::default() });
        assert_eq!(c.status_text(), "Music");
    }

    #[test]
    fn line_three_and_badge_need_the_art() {
        let prefs = Prefs { art: false, badge: BadgeShows::Artist, ..Prefs::default() };
        let c = Card::new(&song(), &prefs);
        assert!(c.lines[2].is_none() && c.badge.is_none() && c.art.is_none());
    }

    #[test]
    fn badge_is_the_artists_picture() {
        let prefs = Prefs { badge: BadgeShows::Artist, ..Prefs::default() };
        let c = Card::new(&song(), &prefs);
        let a = serde_json::to_value(activity(&c)).unwrap();
        assert_eq!(a["assets"]["small_image"], "https://img/a");
        assert_eq!(a["assets"]["small_text"], "Imagine Dragons");
        // No picture found: no badge, rather than an empty one.
        let c = Card::new(&Presence { artist_pic: None, ..song() }, &prefs);
        let a = serde_json::to_value(activity(&c)).unwrap();
        assert!(a["assets"]["small_image"].is_null() && a["assets"]["large_image"] == "https://img/1");
    }

    #[test]
    fn badge_can_be_the_picked_app_icon() {
        let prefs = Prefs { badge: BadgeShows::AppIcon, ..Prefs::default() };
        let a = serde_json::to_value(activity(&Card::new(&song(), &prefs))).unwrap();
        assert_eq!(a["assets"]["small_image"], "https://aerimusic.app/badge/vinyl.png");
        assert_eq!(a["assets"]["small_text"], APP_NAME);
        // Renamed, it's named that way.
        let c = Card::new(&song(), &Prefs { app_name: "Tunes".into(), ..prefs });
        assert_eq!(c.badge.unwrap().name, "Tunes");
        assert!(Card::new(&song(), &Prefs::default()).badge.is_none());
    }

    #[test]
    fn every_app_icon_has_its_badge_on_the_website() {
        for v in crate::appicon::ALL {
            let url = v.badge_url();
            assert!(std::path::Path::new(&format!("site/badge/{}.png", v.id)).exists(), "{url}");
            assert_eq!(crate::appicon::Variant::by_badge_url(&url).map(|b| b.id), Some(v.id));
            assert!(url.len() <= 256);
        }
    }

    #[test]
    fn badge_switch_saved_before_it_had_choices_still_loads() {
        let p: Prefs = serde_json::from_str(r#"{"badge":true}"#).unwrap();
        assert_eq!(p.badge, BadgeShows::AppIcon);
        let p: Prefs = serde_json::from_str(r#"{"badge":false,"when_paused":true}"#).unwrap();
        assert_eq!((p.badge, p.when_paused), (BadgeShows::Nothing, true));
        let p: Prefs = serde_json::from_str(&serde_json::to_string(&Prefs { badge: BadgeShows::Artist, ..Prefs::default() }).unwrap()).unwrap();
        assert_eq!(p.badge, BadgeShows::Artist);
    }

    #[test]
    fn button_goes_out_within_discords_limits() {
        let a = serde_json::to_value(activity(&Card::new(&song(), &Prefs::default()))).unwrap();
        assert_eq!(a["buttons"], serde_json::json!([{ "label": "Listen on YouTube Music", "url": SONG_URL }]));
        for page in Page::ALL {
            assert!(page.button().chars().count() <= 32, "{page:?}");
        }
        // Switched off, none are sent: Discord turns down an empty list.
        let c = Card::new(&song(), &Prefs { show_buttons: false, ..Prefs::default() });
        assert!(c.buttons.is_empty());
        assert!(serde_json::to_value(activity(&c)).unwrap()["buttons"].is_null());
    }

    #[test]
    fn same_card_allows_clock_drift_not_seeks_or_edits() {
        let prefs = Prefs::default();
        let c = Card::new(&song(), &prefs);
        let at = |start_ms: i64| Card::new(&Presence { start_ms, end_ms: song().end_ms.map(|e| e + start_ms - song().start_ms), ..song() }, &prefs);
        assert!(c.same(&at(song().start_ms + 150)));
        assert!(!c.same(&at(song().start_ms + 5_000)));
        assert!(!c.same(&Card::new(&song(), &Prefs { app_name: "Mine".into(), ..Prefs::default() })));
        // Paused, the clock doesn't show.
        let paused = |start_ms: i64| Card::new(&Presence { paused: true, start_ms, ..song() }, &prefs);
        assert!(paused(0).same(&paused(60_000)));
    }

    #[test]
    fn paused_drops_the_progress_bar() {
        let c = Card::new(&Presence { paused: true, ..song() }, &Prefs::default());
        assert_eq!(c.times, None);
        assert!(Card::new(&song(), &Prefs::default()).times.is_some());
    }

    #[test]
    fn jam_button_only_in_a_room() {
        let prefs = Prefs { buttons: [Page::Jam, Page::None], ..Prefs::default() };
        assert!(Card::new(&song(), &prefs).buttons.is_empty());
        let link = "https://aerimusic.app/jam/?c=ABC234";
        let c = Card::new(&Presence { jam: Some(link.into()), ..song() }, &prefs);
        assert_eq!(c.buttons, vec![("Listen together", link.to_owned())]);
    }

    #[test]
    fn links_and_buttons_skip_missing_pages() {
        let prefs = Prefs {
            lines: [Show::Album, Show::Artist, Show::Title],
            links: [true, true],
            art_link: true,
            buttons: [Page::Album, Page::Artist],
            ..Prefs::default()
        };
        let c = Card::new(&song(), &prefs);
        // No album id: the album line isn't a link, and the artwork opens the song.
        assert_eq!(c.lines[0].as_ref().and_then(|l| l.url.clone()), None);
        assert_eq!(c.lines[1].as_ref().and_then(|l| l.url.as_deref()), Some(ARTIST_URL));
        assert_eq!(c.art_url.as_deref(), Some(SONG_URL));
        assert_eq!(c.buttons, vec![("View artist", ARTIST_URL.to_owned())]);
    }

    #[test]
    fn same_button_twice_shows_once() {
        let prefs = Prefs { buttons: [Page::Song, Page::Song], ..Prefs::default() };
        assert_eq!(Card::new(&song(), &prefs).buttons.len(), 1);
    }

    #[test]
    fn empty_status_line_falls_back_to_the_name() {
        let prefs = Prefs { lines: [Show::Nothing, Show::Artist, Show::Album], ..Prefs::default() };
        let c = Card::new(&song(), &prefs);
        assert_eq!((c.status, c.status_text()), (Status::Name, APP_NAME));
    }

    #[test]
    fn prefs_saved_before_a_field_existed_still_load() {
        let p: Prefs = serde_json::from_str(r#"{"when_paused":true}"#).unwrap();
        assert_eq!(p, Prefs { when_paused: true, ..Prefs::default() });
    }

    #[test]
    fn lyrics_are_on_by_default_even_for_old_settings() {
        assert!(Prefs::default().lyrics);
        let p: Prefs = serde_json::from_str(r#"{"hide_details":true}"#).unwrap();
        assert!(p.lyrics);
        let off = serde_json::to_string(&Prefs { lyrics: false, ..Prefs::default() }).unwrap();
        assert!(off.contains(r#""lyrics":false"#), "{off}");
        assert!(!serde_json::from_str::<Prefs>(&off).unwrap().lyrics);
    }

    #[test]
    fn lyric_card_follows_the_spotify_lyrics_layout() {
        let prefs = Prefs { badge: BadgeShows::Artist, ..Prefs::default() };
        let c = Card::lyrics(&song(), &prefs, "Pain, you made me a believer", Some("Pain, you break me down"));
        let a = serde_json::to_value(activity(&c)).unwrap();
        assert_eq!(a["details"], "Believer — Imagine Dragons");
        assert_eq!(a["state"], "Pain, you made me a believer");
        assert_eq!(a["assets"]["large_image"], "https://img/1");
        assert_eq!(a["assets"]["large_text"], "Pain, you break me down");
        assert_eq!(a["assets"]["small_image"], "https://img/a");
        assert_eq!(a["timestamps"]["start"], 1000);
        assert_eq!(a["buttons"][0]["url"], SONG_URL);
        assert_eq!(a["status_display_type"], 2);
        assert_eq!(c.status_text(), "Believer — Imagine Dragons");
    }

    #[test]
    fn next_line_needs_the_art_and_pause_drops_the_timer() {
        let prefs = Prefs { art: false, ..Prefs::default() };
        let c = Card::lyrics(&song(), &prefs, "line", Some("next"));
        assert!(c.art.is_none() && c.lines[2].is_none());
        let paused = Card::lyrics(&Presence { paused: true, ..song() }, &Prefs::default(), "line", Some("next"));
        assert_eq!(paused.times, None);
        let hidden = Card::lyrics(&song(), &Prefs { hide_details: true, ..Prefs::default() }, "line", Some("next"));
        assert_eq!(hidden, Card { name: None, status: Status::Name, ..Default::default() });
    }

    #[test]
    fn lyric_card_without_artist_or_title_still_reads() {
        let c = Card::lyrics(&Presence { artist: "  ".into(), ..song() }, &Prefs::default(), "line", None);
        assert_eq!(c.lines[0].as_ref().map(|l| l.text.as_str()), Some("Believer"));
    }

    #[test]
    fn desired_tolerates_clock_drift_not_seeks() {
        let d = |lyric_ms: f64| Desired {
            presence: song(),
            prefs: Prefs::default(),
            lyrics: None,
            lyric_ms,
            playing: true,
            speed: 1.0,
        };
        assert!(d(1500.0).same(&d(1000.0), Duration::from_millis(400)));
        assert!(!d(5000.0).same(&d(1000.0), Duration::from_millis(400)));
        let paused = |lyric_ms: f64| Desired { playing: false, ..d(lyric_ms) };
        assert!(paused(1000.0).same(&paused(1000.0), Duration::from_secs(30)));
        assert!(!d(1000.0).same(&paused(1000.0), Duration::from_secs(1)));
    }

    fn dense_lyrics() -> Arc<LyricsPlan> {
        let lines = (0..25)
            .map(|i| crate::lyrics::Line { start: i * 1000, dur: 1000, text: format!("line {i}"), ..Default::default() })
            .collect();
        let lyr = crate::lyrics::Lyrics {
            lines,
            sync: crate::lyrics::Sync::Line,
            provider: crate::lyrics::Provider::LrclibSynced,
            language: None,
            songwriters: Vec::new(),
            unison: None,
        };
        Arc::new(discord_plan::from_lyrics(&lyr, 25_000).unwrap())
    }

    #[test]
    fn worker_schedules_lyrics_inside_the_rate_limit() {
        let plan = dense_lyrics();
        let want = Desired { presence: song(), prefs: Prefs::default(), lyrics: Some(Arc::clone(&plan)), lyric_ms: 0.0, playing: true, speed: 1.0 };
        let mut w = Worker::default();
        let t0 = Instant::now();
        w.update(Some(want), t0);
        let mut sent: Vec<Instant> = Vec::new();
        let mut states: Vec<String> = Vec::new();
        let mut now = t0;
        while now < t0 + Duration::from_secs(25) {
            now += Duration::from_millis(50);
            let Some(action) = w.tick(now) else { continue };
            match &action {
                Action::Show { card, .. } => {
                    let state = card.lines[1].as_ref().expect("lyric line").text.clone();
                    assert!(state.chars().count() <= 128, "{state}");
                    states.push(state);
                }
                Action::Clear => panic!("cleared while playing"),
            }
            w.commit(&action, now);
            sent.push(now);
            let in_window = sent.iter().filter(|&&t| now.duration_since(t) < RATE_WINDOW).count();
            assert!(in_window <= RATE_CALLS, "{in_window} frames in the 20 s before {now:?}");
        }
        // Dense lyrics: a handful of grouped lines, never one per second, and it keeps up.
        assert!(states.len() >= 4 && states.len() <= 8, "{} frames: {states:?}", states.len());
        let last = states.last().unwrap();
        let last_n: usize = last.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0);
        assert!(last_n >= 19, "kept up only to {last}");
    }

    #[test]
    fn worker_pauses_and_clears_without_spending_a_slot() {
        let plan = dense_lyrics();
        let mut w = Worker::default();
        let t0 = Instant::now();
        let playing = Desired { presence: song(), prefs: Prefs::default(), lyrics: Some(Arc::clone(&plan)), lyric_ms: 0.0, playing: true, speed: 1.0 };
        w.update(Some(playing.clone()), t0);
        let at = t0 + Duration::from_millis(450);
        let action = w.tick(at).expect("first frame");
        w.commit(&action, at);
        assert_eq!(w.rl.len(), 1);
        let t1 = at + Duration::from_secs(1);
        // Paused: without "show when paused" the card goes away, whatever the ledger says.
        let paused = Desired { presence: Presence { paused: true, ..song() }, playing: false, lyric_ms: 1450.0, prefs: Prefs { when_paused: false, ..Prefs::default() }, ..playing.clone() };
        w.update(Some(paused), t1);
        assert!(matches!(w.tick(t1), Some(Action::Clear)));
        assert_eq!(w.rl.len(), 1);
        // Kept while paused: a single line with no timer.
        let kept = Desired { prefs: Prefs { when_paused: true, ..Prefs::default() }, ..Desired { presence: Presence { paused: true, ..song() }, playing: false, lyric_ms: 2450.0, ..playing.clone() } };
        w.update(Some(kept), t1 + Duration::from_secs(1));
        let Some(Action::Show { card, planned }) = w.tick(t1 + Duration::from_secs(1)) else { panic!("paused card") };
        assert!(planned.is_none());
        assert_eq!(card.times, None);
        assert_eq!(card.lines[0].as_ref().map(|l| l.text.as_str()), Some("Believer — Imagine Dragons"));
        assert_eq!(card.lines[1].as_ref().map(|l| l.text.as_str()), Some("line 2"));
    }
}
