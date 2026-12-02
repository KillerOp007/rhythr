//! HUD overlay: side-stat panels, health/progress bars, the combo ring, the
//! faint centre combo number and the title header: everything the game draws
//! on top of the 3D playfield.
//!
//! This module is pure CPU work: it rasterises the bundled font into a
//! coverage atlas once, derives the running stats for a song time, and emits
//! flat 2D [`HudVertex`] quads in **pixel space** (origin top-left). The
//! renderer uploads the atlas as an R8 texture and draws the quads in an
//! orthographic overlay pass over the scene. Every element is gated by the
//! player's config toggles, so turning one off in-game turns it off here too.

use fontdue::{Font, FontSettings};

use crate::config::srgb8_to_linear;
use crate::mod_icons::{Icon, ModIcons};
use rhythia_formats::map::Map;
use rhythia_formats::rhr::Replay;
use rhythia_sim::hitreg::{hit_window_ms, judge, MatchOutcome};

const FONT_BYTES: &[u8] = include_bytes!("../assets/hud-font.ttf");
/// Glyphs are rasterised once at this pixel height; text quads scale from it.
const BASE_PX: f32 = 96.0;
const ATLAS_W: usize = 2048;

/// A single overlay vertex in pixel space (origin top-left). `mode` selects
/// solid fill (0), sampling the glyph atlas as coverage (1), or a mod icon
/// from its own atlas (5); 2 to 4 are the results screen's cover, its blur
/// and the fail vignette.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct HudVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
    pub mode: f32,
    pub _pad: f32,
}

impl HudVertex {
    fn new(pos: [f32; 2], uv: [f32; 2], color: [f32; 4], mode: f32) -> HudVertex {
        HudVertex {
            pos,
            uv,
            color,
            mode,
            _pad: 0.0,
        }
    }
}

/// Placement metrics (at [`BASE_PX`]) plus the glyph's atlas rectangle.
#[derive(Clone, Copy, Default)]
struct Glyph {
    // Atlas pixel rectangle.
    ax: f32,
    ay: f32,
    aw: f32,
    ah: f32,
    // Baseline-relative metrics, y-up, at BASE_PX.
    xmin: f32,
    ymin: f32,
    advance: f32,
    present: bool,
}

/// The character an atlas draws where none of its fonts has the real one.
const MISSING_GLYPH: char = '\u{fffd}';

/// A coverage atlas plus the metrics to lay text out.
///
/// Printable ASCII is always present. Anything else is added on demand by
/// [`FontAtlas::ensure_chars`], because song titles are not ASCII: one map
/// in twenty-five carries Cyrillic, Japanese, Greek or an accented Latin
/// letter in its title, difficulty or mapper name, and those used to be
/// dropped one character at a time with nothing said, so `Б.А.У. - Гнида`
/// rendered as `..`.
pub struct FontAtlas {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>, // R8 coverage, row-major
    glyphs: std::collections::HashMap<char, Glyph>,
    /// Tried in order per character. The game ships four (a default, a
    /// second one, a Japanese face and arial) and the bundled
    /// approximation is always last, so a title reaches for the real font
    /// first and still gets drawn when the game's assets are not
    /// available.
    fonts: Vec<Font>,
    /// Everything currently rasterised, so a rebuild can start from what
    /// the atlas already had rather than losing it.
    chars: std::collections::BTreeSet<char>,
}

impl FontAtlas {
    /// Rasterise the HUD font into a packed coverage atlas. `custom` is the
    /// game's own font (extracted from the user's install); the bundled
    /// DejaVu approximation is the fallback.
    pub fn new(custom: Option<&[u8]>) -> FontAtlas {
        FontAtlas::with_fonts(custom.into_iter().collect::<Vec<_>>().as_slice())
    }

    /// As [`FontAtlas::new`], but with a whole fallback chain: each
    /// character is drawn by the first font that actually has it, and the
    /// bundled face is appended as the last resort.
    pub fn with_fonts(custom: &[&[u8]]) -> FontAtlas {
        let mut fonts: Vec<Font> = custom
            .iter()
            .filter_map(|b| Font::from_bytes(*b, FontSettings::default()).ok())
            .collect();
        fonts
            .push(Font::from_bytes(FONT_BYTES, FontSettings::default()).expect("bundled HUD font"));

        let mut atlas = FontAtlas {
            width: ATLAS_W,
            height: 1,
            pixels: Vec::new(),
            glyphs: std::collections::HashMap::new(),
            fonts,
            chars: (32u8..127).map(|c| c as char).collect(),
        };
        atlas.chars.insert(MISSING_GLYPH);
        atlas.rebuild();
        atlas
    }

    /// Adds every character of `text` that is not in the atlas yet, and
    /// returns whether anything changed (the caller has to re-upload the
    /// texture if so).
    ///
    /// Call it with the strings about to be drawn before drawing them.
    /// Doing it per render rather than per frame is deliberate: the work is
    /// a full repack, and the set of strings a render draws is fixed before
    /// the first frame.
    pub fn ensure_chars(&mut self, text: &str) -> bool {
        let added: Vec<char> = text.chars().filter(|c| !self.chars.contains(c)).collect();
        if added.is_empty() {
            return false;
        }
        self.chars.extend(added);
        self.rebuild();
        true
    }

    /// The first font in the chain that has this character, or None when
    /// none of them does (CJK without the game's Japanese face, say).
    fn font_for(&self, ch: char) -> Option<&Font> {
        self.fonts
            .iter()
            .find(|f| f.lookup_glyph_index(ch) != 0)
            // A space has no outline and legitimately maps to glyph 0 in
            // some faces; it still has to be measured, so fall back to the
            // first font rather than treating it as missing.
            .or_else(|| (ch == ' ').then(|| &self.fonts[0]))
    }

    /// Rasterises `self.chars` into a freshly packed atlas.
    fn rebuild(&mut self) {
        let mut cells: Vec<(char, fontdue::Metrics, Vec<u8>)> =
            Vec::with_capacity(self.chars.len());
        for &c in &self.chars {
            // A character no font covers is drawn as the replacement mark
            // rather than skipped, so a title that cannot be rendered says
            // "something was here" instead of quietly closing the gap.
            let (font, glyph) = match self.font_for(c) {
                Some(f) => (f, c),
                None => match self.font_for(MISSING_GLYPH) {
                    Some(f) => (f, MISSING_GLYPH),
                    None => (&self.fonts[0], '?'),
                },
            };
            let (m, bm) = font.rasterize(glyph, BASE_PX);
            cells.push((c, m, bm));
        }

        // Shelf-pack into a fixed-width atlas.
        let (mut x, mut y, mut row_h) = (0usize, 0usize, 0usize);
        let mut placed: Vec<(usize, usize)> = Vec::with_capacity(cells.len());
        for (_, m, _) in &cells {
            if x + m.width + 1 > ATLAS_W {
                x = 0;
                y += row_h + 1;
                row_h = 0;
            }
            placed.push((x, y));
            x += m.width + 1;
            row_h = row_h.max(m.height);
        }
        let height = (y + row_h + 1).max(1).next_power_of_two();

        let mut pixels = vec![0u8; ATLAS_W * height];
        let mut glyphs = std::collections::HashMap::with_capacity(cells.len());
        for ((ch, m, bm), (px, py)) in cells.iter().zip(placed.iter()) {
            for row in 0..m.height {
                let dst = (py + row) * ATLAS_W + px;
                let src = row * m.width;
                pixels[dst..dst + m.width].copy_from_slice(&bm[src..src + m.width]);
            }
            glyphs.insert(
                *ch,
                Glyph {
                    ax: *px as f32,
                    ay: *py as f32,
                    aw: m.width as f32,
                    ah: m.height as f32,
                    xmin: m.xmin as f32,
                    ymin: m.ymin as f32,
                    advance: m.advance_width,
                    present: true,
                },
            );
        }

        self.height = height;
        self.pixels = pixels;
        self.glyphs = glyphs;
    }

    fn glyph(&self, ch: char) -> Option<&Glyph> {
        // Falling back to the replacement mark keeps a caller that forgot
        // ensure_chars from silently shortening the string instead.
        self.glyphs
            .get(&ch)
            .or_else(|| self.glyphs.get(&MISSING_GLYPH))
            .filter(|g| g.present)
    }

    /// Advance width of `text` at pixel size `px`.
    pub fn measure(&self, text: &str, px: f32) -> f32 {
        let scale = px / BASE_PX;
        text.chars()
            .filter_map(|c| self.glyph(c))
            .map(|g| g.advance * scale)
            .sum()
    }
}

impl Default for FontAtlas {
    fn default() -> Self {
        Self::new(None)
    }
}

/// Every string a render draws that did not come from a number: the song,
/// its difficulty name, its mappers and the player. Hand this to
/// [`crate::Renderer::ensure_hud_text`] before rendering so the atlas has
/// the characters they are written in.
///
/// A ghost race draws two players, so pass its replay through here too.
pub fn atlas_text(map: &Map, replay: &Replay) -> String {
    let mut s = String::new();
    s.push_str(&map.meta.song_name);
    s.push_str(&map.meta.title);
    s.push_str(&map.meta.custom_difficulty_name);
    for m in &map.meta.mappers {
        s.push_str(m);
    }
    s.push_str(&replay.player_name);
    s
}

/// Horizontal anchor for a laid-out string.
#[derive(Clone, Copy, PartialEq)]
#[allow(dead_code)] // Left/Right are used as element layout grows.
enum Align {
    Left,
    Center,
    Right,
}

/// Accumulates overlay geometry in pixel space.
struct HudBuilder<'a> {
    atlas: &'a FontAtlas,
    verts: Vec<HudVertex>,
}

impl<'a> HudBuilder<'a> {
    fn new(atlas: &'a FontAtlas) -> HudBuilder<'a> {
        HudBuilder {
            atlas,
            verts: Vec::new(),
        }
    }

    /// A solid (untextured) rectangle.
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) {
        if color[3] <= 0.0 || w <= 0.0 || h <= 0.0 {
            return;
        }
        let z = [0.0, 0.0];
        let (x0, y0, x1, y1) = (x, y, x + w, y + h);
        let quad = [
            HudVertex::new([x0, y0], z, color, 0.0),
            HudVertex::new([x1, y0], z, color, 0.0),
            HudVertex::new([x1, y1], z, color, 0.0),
            HudVertex::new([x0, y0], z, color, 0.0),
            HudVertex::new([x1, y1], z, color, 0.0),
            HudVertex::new([x0, y1], z, color, 0.0),
        ];
        self.verts.extend_from_slice(&quad);
    }

    /// A thin line segment as a quad of width `thick`.
    fn line(&mut self, a: [f32; 2], b: [f32; 2], thick: f32, color: [f32; 4]) {
        if color[3] <= 0.0 {
            return;
        }
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-3 {
            return;
        }
        let (nx, ny) = (-dy / len * thick * 0.5, dx / len * thick * 0.5);
        let z = [0.0, 0.0];
        let p = [
            [a[0] + nx, a[1] + ny],
            [b[0] + nx, b[1] + ny],
            [b[0] - nx, b[1] - ny],
            [a[0] - nx, a[1] - ny],
        ];
        for &[i, j, k] in &[[0usize, 1, 2], [0, 2, 3]] {
            self.verts.push(HudVertex::new(p[i], z, color, 0.0));
            self.verts.push(HudVertex::new(p[j], z, color, 0.0));
            self.verts.push(HudVertex::new(p[k], z, color, 0.0));
        }
    }

    /// Lay out `text` at pixel size `px`, anchored at (`x`, baseline `y`).
    /// Returns the advanced pen x.
    fn text(&mut self, text: &str, x: f32, y: f32, px: f32, align: Align, color: [f32; 4]) -> f32 {
        let scale = px / BASE_PX;
        let start = match align {
            Align::Left => x,
            Align::Center => x - self.atlas.measure(text, px) * 0.5,
            Align::Right => x - self.atlas.measure(text, px),
        };
        let mut pen = start;
        let (aw, ah) = (self.atlas.width as f32, self.atlas.height as f32);
        for c in text.chars() {
            let Some(g) = self.atlas.glyph(c) else {
                continue;
            };
            if g.aw > 0.0 && g.ah > 0.0 && color[3] > 0.0 {
                let gx = pen + g.xmin * scale;
                let gy = y - (g.ymin + g.ah) * scale; // top edge, y-down screen
                let (gw, gh) = (g.aw * scale, g.ah * scale);
                let (u0, v0) = (g.ax / aw, g.ay / ah);
                let (u1, v1) = ((g.ax + g.aw) / aw, (g.ay + g.ah) / ah);
                let quad = [
                    HudVertex::new([gx, gy], [u0, v0], color, 1.0),
                    HudVertex::new([gx + gw, gy], [u1, v0], color, 1.0),
                    HudVertex::new([gx + gw, gy + gh], [u1, v1], color, 1.0),
                    HudVertex::new([gx, gy], [u0, v0], color, 1.0),
                    HudVertex::new([gx + gw, gy + gh], [u1, v1], color, 1.0),
                    HudVertex::new([gx, gy + gh], [u0, v1], color, 1.0),
                ];
                self.verts.extend_from_slice(&quad);
            }
            pen += g.advance * scale;
        }
        pen
    }

    /// One mod icon, `size` tall, its left edge at `x` and centred on `cy`,
    /// in its own colours at `alpha`. Returns its width.
    fn icon(&mut self, icon: &Icon, x: f32, cy: f32, size: f32, alpha: f32) -> f32 {
        let w = size * icon.aspect;
        if alpha > 0.0 && size > 0.0 {
            let (x0, y0, x1, y1) = (x, cy - size * 0.5, x + w, cy + size * 0.5);
            let [u0, v0, u1, v1] = icon.uv;
            let c = [1.0, 1.0, 1.0, alpha];
            let quad = [
                HudVertex::new([x0, y0], [u0, v0], c, 5.0),
                HudVertex::new([x1, y0], [u1, v0], c, 5.0),
                HudVertex::new([x1, y1], [u1, v1], c, 5.0),
                HudVertex::new([x0, y0], [u0, v0], c, 5.0),
                HudVertex::new([x1, y1], [u1, v1], c, 5.0),
                HudVertex::new([x0, y1], [u0, v1], c, 5.0),
            ];
            self.verts.extend_from_slice(&quad);
        }
        w
    }
}

/// Running gameplay values at a given song time, ready to render.
#[derive(Clone, Copy, Debug)]
pub struct HudStats {
    pub score: i64,
    pub points: f32,
    pub combo: u32,
    pub misses: u32,
    pub hits: u32,
    pub resolved: u32,
    pub accuracy_pct: f32,
    pub health: f32,
    pub grade: Grade,
    /// Milliseconds since the most recent hit (drives the combo ring's
    /// fill/wobble animation). Very large before the first hit.
    pub ms_since_hit: f64,
    /// Milliseconds since the most recent miss (drives the ring's drain
    /// animation). Very large before the first miss.
    pub ms_since_miss: f64,
    /// Combo ring side count. A stateful tier (+1 per full ring, −1 per
    /// miss), not derivable from the combo alone.
    pub ring_sides: u32,
    /// The ring's target fill fraction.
    pub ring_progress: f32,
    /// The fill the ring had when the last miss registered (drain start).
    pub ring_fill_at_miss: f32,
}

/// Letter grade. SS to D come from the accuracy. F is what is left: an
/// accuracy under 80%, or a run that died whatever it scored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grade {
    SS,
    S,
    A,
    B,
    C,
    D,
    /// Under 80% accuracy, or the run failed. The second is not an accuracy
    /// band: the game's own results screen shows F on a 99.23% run that
    /// ran out of health. That is decided where a result is drawn.
    F,
}

impl Grade {
    /// Grade from an accuracy percentage (0..100). The game's thresholds,
    /// as the Rhythia team gave them on 2.12.2026: SS 100%, S ≥98%, A ≥95%,
    /// B ≥90%, C ≥85%, D ≥80%, F below. Before that rhythr had S from 99%
    /// and D as the floor of a passed run.
    pub fn from_accuracy(acc: f32) -> Grade {
        match acc {
            a if a >= 100.0 => Grade::SS,
            a if a >= 98.0 => Grade::S,
            a if a >= 95.0 => Grade::A,
            a if a >= 90.0 => Grade::B,
            a if a >= 85.0 => Grade::C,
            a if a >= 80.0 => Grade::D,
            _ => Grade::F,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Grade::SS => "SS",
            Grade::S => "S",
            Grade::A => "A",
            Grade::B => "B",
            Grade::C => "C",
            Grade::D => "D",
            Grade::F => "F",
        }
    }

    /// sRGB colour, read out of the game's own rating textures
    /// (`Textures/Game/ratings/score_*.png`) rather than off a screenshot.
    /// The two agree exactly where both exist: a real results-screen capture
    /// draws its F in #a31719, which is score_F.png's own colour to the
    /// byte, so the game tints these badges with nothing. That is what
    /// makes the textures authoritative here, and it is why every value
    /// below changed slightly from the screenshot-picked set that preceded
    /// it (a screenshot had been through a scale and a compressor).
    pub fn color(self) -> [u8; 3] {
        match self {
            Grade::SS => [150, 82, 227], // #9652e3 deep purple
            Grade::S => [152, 145, 255], // #9891ff blue-violet
            Grade::A => [145, 255, 146], // #91ff92 green
            Grade::B => [231, 255, 192], // #e7ffc0 pale lime
            Grade::C => [252, 247, 179], // #fcf7b3 pale yellow
            Grade::D => [252, 208, 179], // #fcd0b3 pale orange
            Grade::F => [163, 23, 25],   // #a31719 dark red
        }
    }
}

/// Per-note score weight: a note hit at combo `k` is worth `100·k` in the
/// game (the "{k}x" ring is literally the points multiplier, verified at
/// combo 53: 100·(1+…+53) = 143,100, and at 185: 1,720,500). The SCORE is
/// the raw cumulative sum, and the game applies no normalisation.
fn note_multiplier(combo: u32) -> f64 {
    combo as f64
}

/// Per-replay hit resolution, computed once and reused for every frame.
/// A second replay rendered as a ghost for comparison: the parsed replay,
/// its resolved hit state, and the overlay colour (sRGB 0..1).
pub struct GhostInput {
    pub replay: Replay,
    pub state: HudState,
    pub color: [f32; 3],
    /// The map as this ghost's player saw it, with its own geometry mods
    /// (mirror/hardrock) applied, independent of the main side's.
    pub map: Map,
    /// This side's own resolved mods. The whole set travels rather than
    /// just the grid extent, because when only the extent did, this player's
    /// visibility mods were silently dropped from their half of the race.
    pub mods: crate::mods::ResolvedMods,
    /// Whole-map race series (results delta graph), built once per render
    /// after both sides' hit states exist.
    pub race: Option<crate::race::RaceSeries>,
}

pub struct HudState {
    outcome: MatchOutcome,
    /// Per-hit detail for the optional error meters, sorted by hit time.
    hit_details: Vec<HitDetail>,
    /// The hit window this run was played with; a miss resolves this long
    /// after its note, and the meters scale to it.
    window_ms: f64,
    /// The run's speed multiplier. Effects timed in REAL seconds (the miss
    /// X, as the cursor trail already is) have to be converted, because
    /// everything here walks in SONG time and a speed mod makes the two run
    /// at different rates.
    speed: f64,
}

/// Shortens `text` until it fits `max_px`, keeping the end that identifies
/// it: the song, not the "Watching <name> play" lead-in.
///
/// The marker is three ASCII dots, not a single ellipsis character: the
/// glyph atlas holds printable ASCII only, so U+2026 would be neither drawn
/// nor measured: the text would simply lose its first characters with
/// nothing to show for it.
fn fit_to_width(atlas: &FontAtlas, text: &str, px: f32, max_px: f32) -> String {
    if max_px <= 0.0 || atlas.measure(text, px) <= max_px {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    for cut in 1..chars.len() {
        let candidate: String = "...".chars().chain(chars[cut..].iter().copied()).collect();
        if atlas.measure(&candidate, px) <= max_px {
            return candidate;
        }
    }
    "...".to_string()
}

/// One registered hit: when, how early/late, and where the cursor sat
/// relative to the note centre (in grid cells; a note spans ±0.5).
#[derive(Debug, Clone, Copy)]
pub struct HitDetail {
    pub hit_ms: f64,
    /// Positive = late, negative = early.
    pub err_ms: f64,
    pub off_x: f32,
    pub off_y: f32,
}

impl HudState {
    pub fn new(map: &Map, replay: &Replay) -> HudState {
        let window_ms = hit_window_ms(replay);
        let outcome = judge(replay, &map.notes);
        // Cursor position at each hit: frames are time-sorted, so a single
        // merged walk resolves every hit's surrounding frame pair.
        let mut hit_details: Vec<HitDetail> = Vec::new();
        let mut hits: Vec<(f64, usize)> = outcome
            .results
            .iter()
            .filter_map(|r| r.hit_ms.filter(|_| r.hit).map(|t| (t, r.note_index)))
            .collect();
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let frames = &replay.frames;
        let mut fi = 0usize;
        for (t, note_index) in hits {
            while fi + 1 < frames.len() && frames[fi + 1].ms <= t {
                fi += 1;
            }
            let (cx, cy) = if fi + 1 < frames.len() && frames[fi + 1].ms > frames[fi].ms {
                let a = &frames[fi];
                let b = &frames[fi + 1];
                let k = (((t - a.ms) / (b.ms - a.ms)).clamp(0.0, 1.0)) as f32;
                (a.x + (b.x - a.x) * k, a.y + (b.y - a.y) * k)
            } else {
                frames.get(fi).map(|f| (f.x, f.y)).unwrap_or((0.0, 0.0))
            };
            let note = &map.notes[note_index];
            // Cursor frames live in world space (±1.37 around the origin,
            // +y up); notes are grid coordinates, so convert before diffing.
            let (nx, ny) = crate::scene::grid_to_world(note.x, note.y);
            hit_details.push(HitDetail {
                hit_ms: t,
                err_ms: t - note.time_ms as f64,
                off_x: cx - nx,
                off_y: cy - ny,
            });
        }
        HudState {
            outcome,
            hit_details,
            window_ms,
            speed: f64::from(replay.speed).clamp(0.01, 4.0),
        }
    }

    /// Hits registered up to `song_time_ms`, most recent last.
    pub fn hits_until(&self, song_time_ms: f64) -> &[HitDetail] {
        let end = self
            .hit_details
            .partition_point(|d| d.hit_ms <= song_time_ms);
        &self.hit_details[..end]
    }

    /// Running stats at `song_time_ms`: hits/combo/misses derived from the
    /// per-note resolution, score/points interpolated from the replay totals
    /// by hit fraction (the exact in-game score curve isn't in the file).
    pub fn stats_at(&self, map: &Map, replay: &Replay, song_time_ms: f64) -> HudStats {
        let mut hits = 0u32;
        let mut misses = 0u32;
        let mut resolved = 0u32;
        let mut combo = 0u32;
        let mut acc_weight = 0.0f64;
        let mut last_hit_ms = f64::NEG_INFINITY;
        let mut last_miss_ms = f64::NEG_INFINITY;
        let mut ring = RingState::new();
        let mut ring_fill_at_miss = 0.0f32;
        for r in &self.outcome.results {
            let note_t = map.notes[r.note_index].time_ms as f64;
            if r.hit {
                let ht = r.hit_ms.unwrap_or(note_t);
                if ht <= song_time_ms {
                    hits += 1;
                    resolved += 1;
                    combo += 1;
                    acc_weight += note_multiplier(combo);
                    // Cursor reattribution can hand an earlier note a
                    // LATER flag: track the chronological max, not the
                    // note-order last.
                    last_hit_ms = last_hit_ms.max(ht);
                    ring.on_hit(ht);
                }
            } else if note_t + self.window_ms < song_time_ms {
                misses += 1;
                resolved += 1;
                combo = 0;
                last_miss_ms = note_t + self.window_ms;
                ring_fill_at_miss = ring.on_miss(last_miss_ms);
            }
        }
        let accuracy_pct = if hits + misses == 0 {
            100.0
        } else {
            hits as f32 / (hits + misses) as f32 * 100.0
        };
        HudStats {
            // The game's live score is literally 100 per combo step: at 185x
            // it reads 1,720,500 = 100·(1+…+185). No normalisation: the raw
            // formula matches the game frame-for-frame.
            score: (acc_weight * 100.0) as i64,
            points: live_rp(replay.points, accuracy_pct, replay.accuracy_pct),
            combo,
            misses,
            hits,
            resolved,
            accuracy_pct,
            health: health_at(replay, song_time_ms),
            grade: Grade::from_accuracy(accuracy_pct),
            ms_since_hit: (song_time_ms - last_hit_ms).max(0.0),
            ms_since_miss: (song_time_ms - last_miss_ms).max(0.0),
            ring_sides: ring.sides_at(song_time_ms),
            ring_progress: ring.progress(),
            ring_fill_at_miss,
        }
    }

    /// Per-note hit resolution, in note order (for PushBack rendering).
    pub fn results(&self) -> &[rhythia_sim::hitreg::NoteResult] {
        &self.outcome.results
    }

    /// Grid cells of notes missed within the last [`MISS_X_MS`] before
    /// `song_time_ms`, with how long ago each miss registered: the red X
    /// markers the game flashes on a missed note's cell.
    pub fn recent_misses(&self, map: &Map, song_time_ms: f64) -> Vec<(f32, f32, f64)> {
        self.outcome
            .results
            .iter()
            .filter(|r| !r.hit)
            .filter_map(|r| {
                let note = &map.notes[r.note_index];
                // The game decides a miss when the hit window CLOSES. An X at
                // the chart time would pop up while the cursor could still
                // legally take the note.
                let miss_t = note.time_ms as f64 + self.window_ms;
                // Reported as REAL milliseconds, not song ones. The game
                // animates this X off frame time, so at 1.45x a song-time
                // age of 500 ms is only 345 ms of wall clock: the X died
                // early and its 100 ms fade-in collapsed to 69. Converting
                // here keeps every threshold downstream in real time, which
                // is the unit they were measured in. The cursor trail got
                // this correction and the X was named in the same breath and
                // then missed.
                let age = (song_time_ms - miss_t) / self.speed;
                (0.0..MISS_X_MS)
                    .contains(&age)
                    .then_some((note.x, note.y, age))
            })
            .collect()
    }
}

/// Live RP (Rhythia Points) at the current accuracy. The real per-play
/// value is a server-side calculation over the map's star rating (per
/// the Rhythia wiki), which a renderer can't reproduce,
/// but its accuracy response observed in footage is a steep curve above
/// ~90% (0 RP at 92.31%, 2 at 96.67%, 4 at 97.37% on one map, a constant 78
/// through a 100%-accuracy run on another). We model that shape with a
/// cubic above 90% and normalise it to the replay's stored final RP, so a
/// constant-accuracy run shows a constant value and every run ends exactly
/// on its real RP. The estimate is capped at that stored RP: early in a run
/// the accuracy is above its final value, where the curve has no
/// calibration point, and extrapolating it overshot wildly (312 RP showed
/// as 680). The stored RP is what THIS run earned at its final accuracy,
/// not a map ceiling; it is simply the only trustworthy bound we have.
fn live_rp(final_rp: f32, acc_now_pct: f32, acc_final_pct: f32) -> f32 {
    fn curve(acc: f32) -> f32 {
        ((acc - 90.0) / 10.0).max(0.0).powi(3)
    }
    let denom = curve(acc_final_pct);
    if denom <= 1e-6 || final_rp <= 0.0 {
        return final_rp.max(0.0);
    }
    (final_rp * curve(acc_now_pct) / denom).min(final_rp)
}

/// Linear-interpolated health (0..1) at `song_time_ms` from the frame stream.
fn health_at(replay: &Replay, t: f64) -> f32 {
    let f = &replay.frames;
    if f.is_empty() {
        return 1.0;
    }
    match f.binary_search_by(|fr| fr.ms.partial_cmp(&t).unwrap_or(std::cmp::Ordering::Less)) {
        Ok(i) => f[i].health,
        Err(0) => f[0].health,
        Err(i) if i >= f.len() => f[f.len() - 1].health,
        Err(i) => {
            let (a, b) = (&f[i - 1], &f[i]);
            let span = (b.ms - a.ms) as f32;
            if span <= 0.0 {
                a.health
            } else {
                let u = ((t - a.ms) as f32 / span).clamp(0.0, 1.0);
                a.health + (b.health - a.health) * u
            }
        }
    }
}

/// Format an integer with thousands separators, e.g. 143100 -> "143,100".
fn thousands(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 {
        format!("-{out}")
    } else {
        out
    }
}

/// Format a song time in ms as `MM:SS` (leading-zero minutes, as the game).
fn clock(ms: f64) -> String {
    let total = (ms.max(0.0) / 1000.0) as i64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// A movable HUD element's on-screen bounds in frame pixels, as actually
/// drawn: the drag editor's hitboxes come straight from these, so hitbox
/// and pixels can never drift apart.
#[derive(Debug, Clone)]
pub struct HudBox {
    pub key: &'static str,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// Scales an element's vertices about its bounds' centre (the drag
/// editor's resize) and returns the new bounds. Text scales with the
/// element (the vertices are already laid out).
fn scale_element(
    verts: &mut [HudVertex],
    bounds: (f32, f32, f32, f32),
    s: f32,
) -> (f32, f32, f32, f32) {
    let (x0, y0, x1, y1) = bounds;
    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
    for v in verts {
        v.pos[0] = cx + (v.pos[0] - cx) * s;
        v.pos[1] = cy + (v.pos[1] - cy) * s;
    }
    (
        cx + (x0 - cx) * s,
        cy + (y0 - cy) * s,
        cx + (x1 - cx) * s,
        cy + (y1 - cy) * s,
    )
}

/// Closes out one movable element: applies the user's position override
/// (normalised centre → pixel translate of everything drawn since `start`)
/// and records the resulting bounds.
fn finish_element(
    b: &mut HudBuilder,
    start: usize,
    key: &'static str,
    hud: &crate::config::HudConfig,
    w: f32,
    h: f32,
    boxes: &mut Vec<HudBox>,
) {
    if b.verts.len() == start {
        return;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for v in &b.verts[start..] {
        x0 = x0.min(v.pos[0]);
        y0 = y0.min(v.pos[1]);
        x1 = x1.max(v.pos[0]);
        y1 = y1.max(v.pos[1]);
    }
    if let Some(p) = hud.positions.get(key) {
        let (dx, dy) = (p[0] * w - (x0 + x1) * 0.5, p[1] * h - (y0 + y1) * 0.5);
        for v in &mut b.verts[start..] {
            v.pos[0] += dx;
            v.pos[1] += dy;
        }
        x0 += dx;
        x1 += dx;
        y0 += dy;
        y1 += dy;
    }
    // The drag editor's resize: scale about the (possibly moved) centre.
    if let Some(&s) = hud.scales.get(key) {
        let s = s.clamp(0.4, 2.5);
        if (s - 1.0).abs() > 1e-3 {
            (x0, y0, x1, y1) = scale_element(&mut b.verts[start..], (x0, y0, x1, y1), s);
        }
    }
    boxes.push(HudBox {
        key,
        x0,
        y0,
        x1,
        y1,
    });
}

/// Playfield geometry the HUD anchors to, in pixels.
pub struct Playfield {
    pub cx: f32,
    pub cy: f32,
    pub half: f32,
}

/// Build all HUD geometry for a frame. Positions/sizes scale with frame size.
#[allow(clippy::too_many_arguments)]
pub fn build_hud(
    atlas: &FontAtlas,
    icons: &ModIcons,
    cfg: &crate::config::SkinConfig,
    state: &HudState,
    stats: &HudStats,
    replay: &Replay,
    map: &Map,
    song_time_ms: f64,
    field: &Playfield,
    miss_marks: &[(f32, f32, f64)],
    width: u32,
    height: u32,
    // Portrait frames (Shorts/TikTok) re-home the stat columns into rows
    // above and below the field. The drag editor can rearrange from there.
    // The caller decides from the OUTPUT frame, not this viewport (a
    // ghost-split half is 8:9 but keeps the landscape layout).
    portrait: bool,
) -> (Vec<HudVertex>, Vec<HudBox>) {
    let hud = &cfg.hud;
    let mut boxes: Vec<HudBox> = Vec::new();
    let mut b = HudBuilder::new(atlas);
    let (w, _h) = (width as f32, height as f32);
    let refd = w.min(_h);
    // Sizes measured against a same-moment game/render pair at the user's
    // settings (ratios of the playfield bracket span).
    let label_px = refd * 0.0163;
    let value_px = refd * 0.0237 * cfg.interface_values_font_size;
    let panel_a = cfg.panel_opacity.clamp(0.0, 1.0);
    let label_col = srgb8_to_linear([138, 138, 146], panel_a);
    let value_col = srgb8_to_linear(cfg.interface_text_color, panel_a);

    // Big faint centre combo number.
    if hud.playfield_combo_text && stats.combo > 0 {
        let el = b.verts.len();
        let cy = field.cy - field.half + field.half * 2.0 * (hud.combo_text_vpos_pct / 100.0);
        // The config font size maps to ~0.44px em per unit at 1440p (190 →
        // "185" 155px wide, measured against the game; DejaVu runs a bit
        // wider than the game's face, hence not a round 0.5).
        let px = hud.combo_text_font_size * 0.44 * refd / 1440.0;
        let col = srgb8_to_linear(hud.combo_text_color, hud.combo_text_opacity);
        b.text(
            &stats.combo.to_string(),
            field.cx,
            cy + px * 0.35,
            px,
            Align::Center,
            col,
        );
        finish_element(&mut b, el, "combo_text", hud, w, _h, &mut boxes);
    }

    // Column centre just past the box; PanelGap pushes it further out.
    // Clamped so the columns stay inside the viewport: the game-true
    // field (half 1.52) fills a split half almost completely, and
    // unclamped columns clip at the frame edge and cross the seam.
    let col_dx = (field.half + refd * 0.085 + cfg.panel_gap * refd / 1440.0)
        .min(field.cx - refd * 0.115)
        .min(w - field.cx - refd * 0.115);
    let left_x = field.cx - col_dx;
    let right_x = field.cx + col_dx;
    let row = refd * 0.132; // vertical stride between stat entries

    // Optional panel background cards behind the stat columns (the
    // portrait rows have no card equivalent).
    if cfg.panel_background_opacity > 0.0 && !portrait {
        let card = srgb8_to_linear(cfg.panel_color, cfg.panel_background_opacity);
        let (cw, ch2) = (refd * 0.16, field.half * 1.9);
        for x in [left_x, right_x] {
            b.rect(x - cw * 0.5, field.cy - ch2 * 0.5, cw, ch2, card);
        }
    }

    // Red X on each freshly missed note's cell: scales/fades in over the
    // first ~100 ms, holds, fades out by 500 ms (from footage; #e83040).
    if hud.miss_effect_opacity > 0.0 {
        for &(mx, my, age) in miss_marks {
            let a_in = (age / 100.0).clamp(0.0, 1.0) as f32;
            let a_out = 1.0 - ((age - 300.0) / (MISS_X_MS - 300.0)).clamp(0.0, 1.0) as f32;
            let alpha = a_in * a_out * hud.miss_effect_opacity;
            let half = refd * 0.032 * (0.6 + 0.4 * a_in);
            let col = srgb8_to_linear([232, 48, 64], alpha);
            let thick = half * 0.42;
            // Two thick strokes, slightly tilted like the game's hand-drawn X.
            let tilt = 0.12f32;
            let (s, c) = (std::f32::consts::FRAC_PI_4 + tilt).sin_cos();
            b.line(
                [mx - half * c, my - half * s],
                [mx + half * c, my + half * s],
                thick,
                col,
            );
            let (s2, c2) = (-std::f32::consts::FRAC_PI_4 + tilt).sin_cos();
            b.line(
                [mx - half * c2, my - half * s2],
                [mx + half * c2, my + half * s2],
                thick,
                col,
            );
        }
    }

    // A label-over-value stat entry, centred on the column.
    let entry = |b: &mut HudBuilder, x: f32, y: f32, label: &str, value: &str, vcol: [f32; 4]| {
        b.text(label, x, y, label_px, Align::Center, label_col);
        b.text(value, x, y + value_px * 1.15, value_px, Align::Center, vcol);
    };

    // The game pins each column's outer slots and spreads the ENABLED
    // entries evenly between them (measured against footage: four entries
    // fill every slot, two sit at both ends, a single one centres on the
    // field). Both columns end level; the left one starts lower to make
    // room for the combo ring's larger footprint.
    let bottom = field.cy - field.half * 0.79 + 3.0 * row;
    let slot_y = move |n: usize, i: usize, top: f32| -> f32 {
        if n <= 1 {
            // A lone entry centres its label+value block on the field.
            field.cy - value_px * 0.4
        } else {
            top + (bottom - top) * i as f32 / (n - 1) as f32
        }
    };
    let top_l = field.cy - field.half * 0.60;
    let top_r = field.cy - field.half * 0.79;
    // PanelAngle fans the entries: level at the field's vertical centre,
    // tilting further the higher/lower an entry sits (the columns lean
    // like billboards in the game's 3D scene; the 1.3 projection factor
    // is measured from footage).
    let fan_tilt = |b: &mut HudBuilder, from: usize, cx: f32, cy: f32| {
        let ang = cfg.panel_angle * (cy - field.cy) / (1.5 * row) * 1.3;
        if ang.abs() < 1e-4 {
            return;
        }
        let (sn, cs) = ang.sin_cos();
        for v in &mut b.verts[from..] {
            let (dx, dy) = (v.pos[0] - cx, v.pos[1] - cy);
            v.pos[0] = cx + dx * cs - dy * sn;
            v.pos[1] = cy + dx * sn + dy * cs;
        }
    };

    // Left group: combo ring, Pauses, Grade, Accuracy. A column beside
    // the field on landscape, a row underneath it on portrait.
    let ln = [hud.combo_ring, hud.pauses, hud.grade, hud.accuracy]
        .iter()
        .filter(|&&e| e)
        .count();
    let row_spread =
        |i: usize, n: usize| -> f32 { w * 0.5 + (i as f32 - (n as f32 - 1.0) * 0.5) * w * 0.22 };
    let bottom_row_y = field.cy + field.half + refd * 0.135;
    let top_row_y = field.cy - field.half - refd * 0.135;
    let mut li = 0usize;
    let next_left = |i: &mut usize| -> (f32, f32) {
        let out = if portrait {
            (row_spread(*i, ln), bottom_row_y)
        } else {
            (left_x, slot_y(ln, *i, top_l))
        };
        *i += 1;
        out
    };
    if hud.combo_ring {
        let el = b.verts.len();
        let (x, y) = next_left(&mut li);
        combo_ring(
            &mut b,
            x,
            y - refd * 0.016,
            refd * 0.048,
            stats,
            srgb8_to_linear(hud.combo_ring_color, hud.combo_ring_opacity),
        );
        finish_element(&mut b, el, "combo_ring", hud, w, _h, &mut boxes);
    }
    if hud.pauses {
        let el = b.verts.len();
        let (x, y) = next_left(&mut li);
        entry(&mut b, x, y, "PAUSES", "0", value_col);
        if !portrait {
            fan_tilt(&mut b, el, x, y + value_px * 0.6);
        }
        finish_element(&mut b, el, "pauses", hud, w, _h, &mut boxes);
    }
    if hud.grade {
        let el = b.verts.len();
        let (x, y) = next_left(&mut li);
        let g = stats.grade;
        b.text(
            g.label(),
            x,
            y + value_px * 0.9,
            value_px * 1.5,
            Align::Center,
            // Its own colour (the game's, per grade) but the panel's
            // opacity: at 1.0 it was the one element that ignored a dimmed
            // HUD and sat there at full strength among faded neighbours.
            srgb8_to_linear(g.color(), panel_a),
        );
        if !portrait {
            fan_tilt(&mut b, el, x, y + value_px * 0.6);
        }
        finish_element(&mut b, el, "grade", hud, w, _h, &mut boxes);
    }
    if hud.accuracy {
        let el = b.verts.len();
        let (x, y) = next_left(&mut li);
        // "--" until the first note resolves; then two decimals, trailing
        // zeros stripped ("92.31%", "100%"), as the game formats it.
        let acc = if stats.resolved == 0 {
            "--".to_string()
        } else {
            let s = format!("{:.2}", stats.accuracy_pct);
            format!("{}%", s.trim_end_matches('0').trim_end_matches('.'))
        };
        entry(&mut b, x, y, "ACCURACY", &acc, value_col);
        if !portrait {
            fan_tilt(&mut b, el, x, y + value_px * 0.6);
        }
        finish_element(&mut b, el, "accuracy", hud, w, _h, &mut boxes);
    }

    // Right group: Score, Points, Misses, Notes. Column on landscape, a
    // row above the field on portrait.
    let rn = [hud.score, hud.points, hud.misses, hud.notes]
        .iter()
        .filter(|&&e| e)
        .count();
    let mut ri = 0usize;
    let right_slot = |i: &mut usize| -> (f32, f32) {
        let out = if portrait {
            (row_spread(*i, rn), top_row_y)
        } else {
            (right_x, slot_y(rn, *i, top_r))
        };
        *i += 1;
        out
    };
    let mut right_cells: Vec<(&'static str, &'static str, String)> = Vec::new();
    if hud.score {
        right_cells.push(("score", "SCORE", thousands(stats.score)));
    }
    if hud.points {
        // RP (Rhythia Points): "--" until a note resolves.
        let pts = if stats.resolved == 0 {
            "--".to_string()
        } else {
            format!("{:.0}", stats.points)
        };
        right_cells.push(("points", "POINTS", pts));
    }
    if hud.misses {
        right_cells.push(("misses", "MISSES", stats.misses.to_string()));
    }
    if hud.notes {
        right_cells.push((
            "notes",
            "NOTES",
            format!("{}/{}", stats.hits, stats.resolved),
        ));
    }
    for (key, label, value) in right_cells {
        let el = b.verts.len();
        let (x, y) = right_slot(&mut ri);
        entry(&mut b, x, y, label, &value, value_col);
        if !portrait {
            fan_tilt(&mut b, el, x, y + value_px * 0.6);
        }
        finish_element(&mut b, el, key, hud, w, _h, &mut boxes);
    }

    // Health bar just below the playfield.
    if hud.health_bar {
        let el = b.verts.len();
        let bw = field.half * 2.0;
        let bx = field.cx - field.half;
        let by = field.cy + field.half + refd * 0.014;
        let bh = (refd * 0.0088).max(2.0);
        let frac = stats.health.clamp(0.0, 1.0);
        // faint track + filled portion
        b.rect(bx, by, bw, bh, srgb8_to_linear([40, 40, 44], 0.6));
        b.rect(
            bx,
            by,
            bw * frac,
            bh,
            srgb8_to_linear(hud.health_bar_color, hud.health_bar_alpha),
        );
        finish_element(&mut b, el, "health_bar", hud, w, _h, &mut boxes);
    }

    // Song progress bar just above the playfield, with its elapsed/total
    // clock, one movable element (the clock belongs to the bar, not the
    // title; user report 16.07.).
    let ty = field.cy - field.half - refd * 0.053;
    if hud.song_progress_bar {
        let el = b.verts.len();
        let dur = replay.length_ms().max(map.meta.duration_ms as f64).max(1.0);
        let frac = (song_time_ms / dur).clamp(0.0, 1.0) as f32;
        let bw = field.half * 2.0;
        let bx = field.cx - field.half;
        let by = field.cy - field.half - refd * 0.016 - refd * 0.0075;
        let bh = (refd * 0.0075).max(2.0);
        // Grey track with a light elapsed portion, as in the footage (the
        // config colour is black there yet the track reads mid-grey).
        b.rect(bx, by, bw, bh, srgb8_to_linear([64, 64, 68], 0.9));
        b.rect(
            bx,
            by,
            bw * frac,
            bh,
            srgb8_to_linear([225, 225, 230], hud.song_progress_alpha),
        );
        let time = format!(
            "{} / {}",
            clock(song_time_ms),
            clock(dur.max(replay.length_ms()))
        );
        b.text(
            &time,
            field.cx,
            ty + refd * 0.024,
            refd * 0.0149,
            Align::Center,
            label_col,
        );
        finish_element(&mut b, el, "song_progress", hud, w, _h, &mut boxes);
    }

    // The run's mods under the health bar: its speed, then every other mod,
    // in the game's own icons where the installation provides them. Without
    // them only the speed shows, in a drawn notation: "S" plus coloured step
    // dots and a +/- sign. Ranked speeds (user-verified): 0.75 S··−, 0.8 S·−,
    // 0.87 S−, 1.0 nothing, 1.15 S+, 1.25 S:+, 1.35 S::+, 1.45 S:::+ (dot
    // columns of two above 1x, single dots below; green→orange→red).
    // Anything else is unranked and shows a slashed circle.
    if hud.speed_label {
        let el = b.verts.len();
        let sy = field.cy + field.half + refd * 0.014 + refd * 0.0088 + refd * 0.020;
        if icons.is_empty() {
            speed_label(&mut b, field.cx, sy, refd, replay.speed, value_col);
        } else {
            let marks = mod_marks(icons, replay, false, false);
            mod_row(&mut b, &marks, field.cx, sy + refd * MOD_ROW_DROP, refd * MOD_ROW_SIZE, Align::Center, w * 0.9, replay.speed, value_col);
        }
        finish_element(&mut b, el, "speed_label", hud, w, _h, &mut boxes);
    }

    // Title header, sitting just above the playfield (as the game).
    if hud.song_info {
        let el = b.verts.len();
        let title = if replay.player_name.is_empty() {
            map.meta.song_name.clone()
        } else {
            format!(
                "Watching {} play {}",
                replay.player_name, map.meta.song_name
            )
        };
        // The only title in the HUD that is not width-fitted: a long name
        // and a long song ran off the frame, and on a split-screen race
        // straight into the other player's half. The limit is the VIEWPORT,
        // not the playfield (the header is allowed to be wider than the
        // brackets, as it is in the game), with a margin so it never touches
        // the edge or the seam.
        let size = refd * 0.0187;
        let title = fit_to_width(b.atlas, &title, size, w * 0.94);
        b.text(&title, field.cx, ty, size, Align::Center, value_col);
        finish_element(&mut b, el, "song_info", hud, w, _h, &mut boxes);
    }

    // Fail vignette, the game's own formula (vignette.fs): a fullscreen
    // radial smoothstep(0.35, 0.85) in red (0.9, 0.05, 0.05), scaled by a
    // strength that grows as health drains. The aspect correction from the
    // shader (p.x *= aspect) is baked into the quad's UVs here.
    if cfg.fail_vignette_opacity > 0.0 {
        let danger = (1.0 - stats.health.clamp(0.0, 1.0)).powi(2);
        let alpha = cfg.fail_vignette_opacity * danger;
        if alpha > 0.002 {
            let aspect = w / _h;
            let color = srgb8_to_linear([230, 13, 13], alpha);
            let (u0, u1) = (0.5 - 0.5 * aspect, 0.5 + 0.5 * aspect);
            let mode = 4.0;
            let v = &mut b.verts;
            let quad = [
                HudVertex::new([0.0, 0.0], [u0, 0.0], color, mode),
                HudVertex::new([w, 0.0], [u1, 0.0], color, mode),
                HudVertex::new([w, _h], [u1, 1.0], color, mode),
                HudVertex::new([0.0, 0.0], [u0, 0.0], color, mode),
                HudVertex::new([w, _h], [u1, 1.0], color, mode),
                HudVertex::new([0.0, _h], [u0, 1.0], color, mode),
            ];
            v.extend_from_slice(&quad);
        }
    }

    // --- Optional renderer extras (not game elements) --------------------
    draw_error_meters(&mut b, cfg, state, song_time_ms, w, _h);

    (b.verts, boxes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_ticker_sits_in_the_top_band_and_is_never_empty() {
        let atlas = super::FontAtlas::new(None);
        for t in [0.0, 4000.0, 8000.0, 11_900.0] {
            let v = super::build_ticker(&atlas, "AUTOPLAY   rendered with rhythr", t, 1920, 1080);
            assert!(!v.is_empty());
            assert!(v.iter().all(|q| q.pos[1] >= 0.0 && q.pos[1] <= 1080.0 * 0.08), "ticker left the top band at {t}");
            assert!(v.iter().any(|q| q.pos[0] >= 0.0 && q.pos[0] <= 1920.0), "nothing visible at {t}");
        }
    }

    use super::*;

    /// The icons of an installation as far as these tests care: a block
    /// per icon, each of its own width.
    fn game_icons() -> ModIcons {
        const NAMES: [&str; 13] = [
            "mod_100",
            "mod_15",
            "mod_25",
            "mod_35",
            "mod_45",
            "mod_87",
            "mod_80",
            "mod_75",
            "mod_hardrock",
            "mod_ghost",
            "mod_nofail",
            "mod_mirror",
            "mod_360",
        ];
        let sources: Vec<(String, Vec<u8>)> = NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut img = image::RgbaImage::new(135, 135);
                for y in 0..135 {
                    for x in 0..60 + 5 * i as u32 {
                        img.put_pixel(x, y, image::Rgba([255, 0, 255, 255]));
                    }
                }
                let mut out = std::io::Cursor::new(Vec::new());
                img.write_to(&mut out, image::ImageFormat::Png).expect("png");
                (name.to_string(), out.into_inner())
            })
            .collect();
        ModIcons::build(&sources).0
    }

    /// A run at `speed` with `mods` on.
    fn run_with(speed: f32, mods: &str) -> (Map, Replay) {
        let (map, mut replay) = missed_note_at(speed);
        replay.mods = mods.into();
        (map, replay)
    }

    fn icon_verts(verts: &[HudVertex]) -> Vec<&HudVertex> {
        verts.iter().filter(|v| v.mode == 5.0).collect()
    }

    #[test]
    fn the_row_is_the_speed_then_every_mod_in_the_replays_order() {
        let icons = game_icons();
        let icon = |n: &str| ModMark::Icon(icons.get(n).expect("icon"));
        let (_, replay) = run_with(1.45, "[\"mod_hardrock\",\"mod_360\",\"mod_ghost\"]");
        let want = vec![icon("mod_45"), icon("mod_hardrock"), icon("mod_360"), icon("mod_ghost")];
        assert_eq!(mod_marks(&icons, &replay, false, false), want);
        assert_eq!(mod_marks(&icons, &replay, true, true), want);

        // Every ranked speed shows its own icon.
        for (speed, name) in [(0.75, "mod_75"), (0.8, "mod_80"), (0.87, "mod_87"), (1.15, "mod_15"), (1.25, "mod_25"), (1.35, "mod_35")] {
            let (_, replay) = run_with(speed, "[]");
            assert_eq!(mod_marks(&icons, &replay, false, false), vec![icon(name)], "{speed}");
        }
    }

    #[test]
    fn an_unmodded_run_shows_its_s_on_the_results_screen_only() {
        let icons = game_icons();
        let (_, replay) = run_with(1.0, "[\"mod_nofail\"]");
        let nofail = ModMark::Icon(icons.get("mod_nofail").expect("icon"));
        assert_eq!(mod_marks(&icons, &replay, false, false), vec![ModMark::Icon(icons.get("mod_nofail").expect("icon"))]);
        assert_eq!(mod_marks(&icons, &replay, true, true), vec![ModMark::Icon(icons.get("mod_100").expect("icon")), nofail]);
    }

    #[test]
    fn what_the_game_has_no_icon_for_is_drawn_or_spelled_out() {
        let icons = game_icons();
        // A speed between the ranked steps keeps the drawn notation.
        let (_, replay) = run_with(1.1, "[\"mod_ghost\"]");
        assert_eq!(mod_marks(&icons, &replay, false, false)[0], ModMark::Speed);
        // A mod without an icon is named on the results screen and left
        // out of the row under the health bar.
        let (_, replay) = run_with(1.0, "[\"mod_sudden_death\",\"mod_ghost\"]");
        let ghost = || ModMark::Icon(icons.get("mod_ghost").expect("icon"));
        assert_eq!(mod_marks(&icons, &replay, false, false), vec![ghost()]);
        assert_eq!(
            mod_marks(&icons, &replay, true, true),
            vec![ModMark::Icon(icons.get("mod_100").expect("icon")), ModMark::Name("SUDDEN DEATH".into()), ghost()]
        );
    }

    #[test]
    fn a_row_is_laid_out_around_its_anchor_and_shrinks_to_its_box() {
        let atlas = FontAtlas::new(None);
        let icons = game_icons();
        let (_, replay) = run_with(1.45, "[\"mod_hardrock\",\"mod_ghost\"]");
        let marks = mod_marks(&icons, &replay, false, false);
        let white = [1.0, 1.0, 1.0, 0.5];
        let bounds = |verts: &[HudVertex]| {
            verts.iter().fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |(x0, y0, x1, y1), v| {
                (x0.min(v.pos[0]), y0.min(v.pos[1]), x1.max(v.pos[0]), y1.max(v.pos[1]))
            })
        };

        let mut b = HudBuilder::new(&atlas);
        mod_row(&mut b, &marks, 500.0, 300.0, 40.0, Align::Center, f32::MAX, replay.speed, white);
        assert_eq!(icon_verts(&b.verts).len(), 18, "three icons, six vertices each");
        assert!(b.verts.iter().all(|v| v.color == [1.0, 1.0, 1.0, 0.5]), "the icons keep their colours and take the alpha");
        let (x0, y0, x1, y1) = bounds(&b.verts);
        assert!(((x0 + x1) * 0.5 - 500.0).abs() < 0.01, "centred on its anchor: {x0}..{x1}");
        assert!((y0 - 280.0).abs() < 0.01 && (y1 - 320.0).abs() < 0.01, "40 tall about 300: {y0}..{y1}");
        let full = x1 - x0;

        let mut b = HudBuilder::new(&atlas);
        mod_row(&mut b, &marks, 500.0, 300.0, 40.0, Align::Left, f32::MAX, replay.speed, white);
        let (x0, _, x1, _) = bounds(&b.verts);
        assert!((x0 - 500.0).abs() < 0.01 && (x1 - x0 - full).abs() < 0.01, "left edge on its anchor: {x0}..{x1}");

        let mut b = HudBuilder::new(&atlas);
        mod_row(&mut b, &marks, 500.0, 300.0, 40.0, Align::Left, full * 0.5, replay.speed, white);
        let (x0, y0, x1, y1) = bounds(&b.verts);
        assert!((x0 - 500.0).abs() < 0.01 && (x1 - x0 - full * 0.5).abs() < 0.01, "half the room, half the row: {x0}..{x1}");
        assert!((y0 - 290.0).abs() < 0.01 && (y1 - 310.0).abs() < 0.01, "and half as tall, still about 300: {y0}..{y1}");
    }

    #[test]
    fn the_mods_sit_under_the_health_bar_in_the_games_icons() {
        let atlas = FontAtlas::new(None);
        let icons = game_icons();
        let (map, replay) = run_with(1.45, "[\"mod_hardrock\"]");
        let cfg = crate::config::SkinConfig::default();
        let state = HudState::new(&map, &replay);
        let stats = state.stats_at(&map, &replay, 500.0);
        let field = Playfield { cx: 960.0, cy: 540.0, half: 400.0 };
        let build = |icons: &ModIcons, cfg: &crate::config::SkinConfig| {
            build_hud(&atlas, icons, cfg, &state, &stats, &replay, &map, 500.0, &field, &[], 1920, 1080, false)
        };

        let (verts, boxes) = build(&icons, &cfg);
        let drawn = icon_verts(&verts);
        assert_eq!(drawn.len(), 12, "the speed and hardrock");
        let (x0, x1) = drawn.iter().fold((f32::MAX, f32::MIN), |(a, b), v| (a.min(v.pos[0]), b.max(v.pos[0])));
        assert!(((x0 + x1) * 0.5 - field.cx).abs() < 0.01, "centred under the field: {x0}..{x1}");
        let bar_bottom = field.cy + field.half + 1080.0 * (0.014 + 0.0088);
        assert!(drawn.iter().all(|v| v.pos[1] > bar_bottom), "below the health bar");
        let el = boxes.iter().find(|b| b.key == "speed_label").expect("the element is there to drag");
        assert!(drawn.iter().all(|v| v.pos[0] >= el.x0 && v.pos[0] <= el.x1 && v.pos[1] >= el.y0 && v.pos[1] <= el.y1));

        // Without an installation the drawn notation stays, and the
        // element with it.
        let (verts, boxes) = build(&ModIcons::default(), &cfg);
        assert!(icon_verts(&verts).is_empty());
        assert!(boxes.iter().any(|b| b.key == "speed_label"));

        // Switched off, nothing of it is drawn.
        let mut off = cfg.clone();
        off.hud.speed_label = false;
        let (verts, boxes) = build(&icons, &off);
        assert!(icon_verts(&verts).is_empty());
        assert!(!boxes.iter().any(|b| b.key == "speed_label"));
    }

    #[test]
    fn the_results_screen_shows_the_run_in_icons_and_keeps_them_in_its_box() {
        let atlas = FontAtlas::new(None);
        let icons = game_icons();
        let all = "[\"mod_hardrock\",\"mod_ghost\",\"mod_nofail\",\"mod_mirror\",\"mod_360\",\"mod_sudden_death\",\"mod_chaos\",\"mod_practice\"]";
        for (w, h, part, portrait) in [
            (1920u32, 1080u32, ResultsPart::Full, false),
            (960, 1080, ResultsPart::Side, false),
            (1080, 1920, ResultsPart::Full, true),
        ] {
            let (map, replay) = run_with(1.0, all);
            let stats = HudState::new(&map, &replay).stats_at(&map, &replay, 2000.0);
            let verts = build_results(&atlas, &replay, &map, &stats, w, h, &icons, part, portrait);
            let drawn = icon_verts(&verts);
            assert_eq!(drawn.len(), 36, "the S of an unmodded run and five mods with icons at {w}x{h}");
            assert!(drawn.iter().all(|v| v.pos[0] >= w as f32 * 0.5 && v.pos[0] <= w as f32), "inside the box at {w}x{h}");
            assert!(verts.iter().all(|v| v.pos[0] <= w as f32 + 0.01), "the names stay in the frame at {w}x{h}");

            let plain = build_results(&atlas, &replay, &map, &stats, w, h, &ModIcons::default(), part, portrait);
            assert!(icon_verts(&plain).is_empty(), "no installation, no icons");
        }
    }

    /// A run with one note and a cursor nowhere near it, at `speed`.
    fn missed_note_at(speed: f32) -> (Map, Replay) {
        let mut map = Map::default();
        map.notes.push(rhythia_formats::map::Note {
            time_ms: 1000,
            x: 0.0,
            y: 0.0,
        });
        let replay = Replay {
            version: 5,
            timestamp_ticks: 0,
            player_name: "t".into(),
            legacy_map_id: String::new(),
            map_id: 0,
            start_from_ms: 0,
            mode: String::new(),
            passed: false,
            mods: "[]".into(),
            spin: false,
            speed,
            total_score: 0,
            accuracy_pct: 0.0,
            hits: 0,
            misses: 1,
            points: 0.0,
            fail_time_ms: -1,
            beatmap_hash: String::new(),
            pitch_lock: false,
            // Far from the note, so it can only be a miss.
            frames: vec![rhythia_formats::rhr::Frame {
                ms: 0.0,
                x: 9.0,
                y: 9.0,
                health: 1.0,
                hit: false,
            }],
            trailing_bytes: 0,
            origin: rhythia_formats::rhr::Origin::Rhr,
        };
        (map, replay)
    }

    /// The game animates the miss X off real frame time, while everything
    /// here walks in song time. Under a speed mod the two diverge, so the X
    /// used to die a third early with its fade-in collapsing to match. The
    /// cursor trail was corrected for exactly this; the X was named in the
    /// same breath and missed. It must now be on screen for the same span of
    /// REAL time whatever the run's speed.
    #[test]
    fn the_miss_x_lasts_the_same_real_time_at_every_speed() {
        let visible_for = |speed: f32| -> f64 {
            let (map, replay) = missed_note_at(speed);
            let st = HudState::new(&map, &replay);
            let closes = 1000.0 + st.window_ms;
            // Step in REAL milliseconds; song time runs faster by `speed`.
            let mut last_visible = 0.0;
            for i in 0..2000 {
                let real_ms = i as f64;
                let song_ms = closes + real_ms * f64::from(speed);
                if !st.recent_misses(&map, song_ms).is_empty() {
                    last_visible = real_ms;
                }
            }
            last_visible
        };
        let one = visible_for(1.0);
        assert!(one > 400.0, "the X was never visible at 1.0x ({one} ms)");
        for speed in [1.45f32, 2.0, 0.75] {
            let got = visible_for(speed);
            assert!(
                (got - one).abs() <= 2.0,
                "at {speed}x the X lasted {got} ms of real time against {one} ms at 1.0x"
            );
        }
    }

    #[test]
    fn grade_thresholds_are_official() {
        // The game's table, as the Rhythia team gave it on 2.12.2026 (a
        // player with an S in the game got an A here): SS 100, S >=98,
        // A >=95, B >=90, C >=85, D >=80, F below.
        assert_eq!(Grade::from_accuracy(100.0), Grade::SS);
        assert_eq!(Grade::from_accuracy(99.0), Grade::S);
        assert_eq!(Grade::from_accuracy(98.0), Grade::S);
        assert_eq!(Grade::from_accuracy(98.99), Grade::S);
        assert_eq!(Grade::from_accuracy(97.99), Grade::A);
        assert_eq!(Grade::from_accuracy(95.0), Grade::A);
        assert_eq!(Grade::from_accuracy(94.99), Grade::B);
        assert_eq!(Grade::from_accuracy(90.0), Grade::B);
        assert_eq!(Grade::from_accuracy(89.99), Grade::C);
        assert_eq!(Grade::from_accuracy(85.0), Grade::C);
        assert_eq!(Grade::from_accuracy(84.99), Grade::D);
        assert_eq!(Grade::from_accuracy(80.0), Grade::D);
        assert_eq!(Grade::from_accuracy(79.99), Grade::F);
        // Footage fixed points stay consistent: 97.83/95.24 A, 92.31 B.
        assert_eq!(Grade::from_accuracy(97.83), Grade::A);
        assert_eq!(Grade::from_accuracy(92.31), Grade::B);
    }

    /// Under 80% the grade is F, also for a run that was played to the
    /// end. rhythr had D as the floor of a passed run until the Rhythia
    /// team gave the table (2.12.2026); D is the band from 80% to 84.99%.
    #[test]
    fn under_80_percent_is_an_f_and_d_starts_at_80() {
        for pct in [0.0, 12.5, 44.44, 77.94, 79.99] {
            assert_eq!(Grade::from_accuracy(pct), Grade::F, "{pct}% is under 80");
        }
        for pct in [80.0, 82.5, 84.99] {
            assert_eq!(Grade::from_accuracy(pct), Grade::D, "{pct}% is a D");
        }
    }

    /// Read out of the shipped rating textures, and confirmed against a
    /// real capture: the F on the game's own results screen is #a31719,
    /// which is score_F.png's own colour, so nothing tints these.
    #[test]
    fn grade_colours_are_the_shipped_ones() {
        assert_eq!(Grade::F.color(), [0xa3, 0x17, 0x19]);
        assert_eq!(Grade::SS.color(), [0x96, 0x52, 0xe3]);
        assert_eq!(Grade::S.color(), [0x98, 0x91, 0xff]);
        assert_eq!(Grade::A.color(), [0x91, 0xff, 0x92]);
        assert_eq!(Grade::B.color(), [0xe7, 0xff, 0xc0]);
        assert_eq!(Grade::C.color(), [0xfc, 0xf7, 0xb3]);
        assert_eq!(Grade::D.color(), [0xfc, 0xd0, 0xb3]);
        // S and SS are deliberately different colours, which a "same
        // family, close enough" simplification would quietly undo.
        assert_ne!(Grade::S.color(), Grade::SS.color());
    }

    /// Feeds hits 100 ms apart starting at t=0; returns (state, end time).
    fn ring_after_hits(n: usize) -> (RingState, f64) {
        let mut r = RingState::new();
        let mut t = 0.0;
        for _ in 0..n {
            t += 100.0;
            r.on_hit(t);
        }
        (r, t)
    }

    #[test]
    fn ring_gains_a_side_every_8_streak_hits_capped_at_octagon() {
        // Clean-run fixed points from footage: 0x/7x triangle, 8x square
        // (empty), 15x square 7/8, 16x pentagon, 24x hexagon, 32x heptagon,
        // 40x octagon full, and stays full (53x, 186x).
        let shape = |n: usize| {
            let (r, t) = ring_after_hits(n);
            (r.sides_at(t), r.progress())
        };
        assert_eq!(shape(0), (3, 0.0));
        assert_eq!(shape(7), (3, 7.0 / 8.0));
        assert_eq!(shape(8), (4, 0.0));
        assert_eq!(shape(15), (4, 7.0 / 8.0));
        assert_eq!(shape(16), (5, 0.0));
        assert_eq!(shape(24), (6, 0.0));
        assert_eq!(shape(32), (7, 0.0));
        assert_eq!(shape(40), (8, 1.0));
        assert_eq!(shape(53), (8, 1.0));
        assert_eq!(shape(186), (8, 1.0));
    }

    #[test]
    fn ring_drops_one_side_per_miss_and_holds_otherwise() {
        // Footage + user 16.07.2026: heptagon → miss → hexagon → miss →
        // pentagon; the shape only ever moves down on a miss (no time
        // decay) and only the streak formula grows it back.
        let (mut r, t) = ring_after_hits(35);
        assert_eq!(r.sides_at(t), 7);
        let fill = r.on_miss(t + 10.0);
        assert!((fill - 3.0 / 8.0).abs() < 1e-6); // 35 % 8 = 3
        assert_eq!(r.sides_at(t + 20.0), 6);
        r.on_miss(t + 400.0);
        assert_eq!(r.sides_at(t + 410.0), 5);
        // Idle time changes nothing.
        assert_eq!(r.sides_at(t + 60_000.0), 5);
        // A couple of hits (not enough to refill) then another miss: one
        // more side gone.
        r.on_hit(t + 700.0);
        r.on_hit(t + 800.0);
        assert_eq!(r.sides_at(t + 810.0), 5);
        r.on_miss(t + 900.0);
        assert_eq!(r.sides_at(t + 910.0), 4);
        r.on_miss(t + 1000.0);
        assert_eq!(r.sides_at(t + 1010.0), 3);
        r.on_miss(t + 1100.0); // never below the triangle
        assert_eq!(r.sides_at(t + 1110.0), 3);
        // Growth follows the pure combo formula past the floor; the octagon
        // needs a true 40+ streak (must NOT refill at ~30 after a miss).
        let mut now = t + 1200.0;
        for _ in 0..24 {
            now += 100.0;
            r.on_hit(now); // streak 24
        }
        assert_eq!((r.sides_at(now), r.progress()), (6, 0.0));
        for _ in 0..16 {
            now += 100.0;
            r.on_hit(now); // streak 40
        }
        assert_eq!((r.sides_at(now), r.progress()), (8, 1.0));
    }

    #[test]
    fn thousands_separates() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(143100), "143,100");
        assert_eq!(thousands(34084600), "34,084,600");
        assert_eq!(thousands(-2500), "-2,500");
    }

    #[test]
    fn resize_scales_an_element_about_its_centre() {
        // A 10x20 box centred at (20, 30), doubled: same centre, 20x40,
        // every vertex twice as far from the centre.
        let mk = |x: f32, y: f32| HudVertex {
            pos: [x, y],
            uv: [0.0, 0.0],
            color: [1.0; 4],
            mode: 0.0,
            _pad: 0.0,
        };
        let mut v = [mk(15.0, 20.0), mk(25.0, 40.0), mk(20.0, 30.0)];
        let nb = scale_element(&mut v, (15.0, 20.0, 25.0, 40.0), 2.0);
        assert_eq!(nb, (10.0, 10.0, 30.0, 50.0));
        assert_eq!(v[0].pos, [10.0, 10.0]);
        assert_eq!(v[1].pos, [30.0, 50.0]);
        assert_eq!(v[2].pos, [20.0, 30.0]);
    }

    #[test]
    fn widget_acc_gap_matches_the_two_rounded_side_displays() {
        // Each side HUD shows its accuracy rounded to 2dp; the widget's
        // gap must be the difference of those DISPLAYED values (93.33 vs
        // 99.11 → -5.78), not the rounded raw difference (-5.772 → -5.77).
        assert!((race_acc_gap(93.334, 99.106) - (-5.78)).abs() < 1e-9);
        assert!((race_acc_gap(100.0, 75.0) - 25.0).abs() < 1e-9);
    }

    #[test]
    fn race_delta_text_shows_sign_and_leader() {
        // Positive = main (left) leads, negative = ghost leads; zero is a
        // dead heat with no leader to colour.
        assert_eq!(race_delta_text(12410), ("+12,410".to_string(), 1));
        assert_eq!(race_delta_text(-300), ("-300".to_string(), -1));
        assert_eq!(race_delta_text(0), ("0".to_string(), 0));
    }

    #[test]
    fn clock_is_mm_ss() {
        assert_eq!(clock(0.0), "00:00");
        assert_eq!(clock(24_751.0), "00:24");
        assert_eq!(clock(443_000.0), "07:23");
        assert_eq!(clock(-5.0), "00:00");
    }

    #[test]
    fn score_weight_is_cumulative_combo() {
        // The verified game formula: a full 53-combo run weighs 1+…+53 = 1431,
        // which scaled by 100 is the game's 143,100 at combo 53.
        let w: f64 = (1..=53).map(note_multiplier).sum();
        assert_eq!(w, 1431.0);
        assert_eq!((w * 100.0) as i64, 143_100);
    }

    #[test]
    fn live_rp_tracks_accuracy_and_lands_on_the_final_value() {
        // A constant-accuracy run shows its final RP the whole way through
        // (the 100%-run footage shows a constant 78).
        assert!((live_rp(78.0, 100.0, 100.0) - 78.0).abs() < 1e-3);
        // At the end the value is exactly the stored RP.
        assert!((live_rp(20.0, 98.1775, 98.1775) - 20.0).abs() < 1e-3);
        // Higher current accuracy than final is capped at the stored RP; below 90%
        // it bottoms out at zero (footage: 0 RP at 92.31% early in a run).
        assert!((live_rp(20.0, 100.0, 98.0) - 20.0).abs() < 1e-3);
        assert!((live_rp(312.0, 100.0, 97.7127) - 312.0).abs() < 1e-3);
        assert_eq!(live_rp(20.0, 88.0, 98.0), 0.0);
        // Degenerate final accuracy doesn't divide by zero.
        assert_eq!(live_rp(5.0, 95.0, 85.0), 5.0);
    }

    #[test]
    fn font_atlas_lays_out_ascii() {
        let atlas = FontAtlas::new(None);
        assert!(atlas.glyph('A').is_some());
        assert!(atlas.glyph('5').is_some());
        // A wider string measures wider.
        assert!(atlas.measure("SCORE", 40.0) > atlas.measure("S", 40.0));
    }

    /// The bug: the atlas was an array of 128 slots over `32..127` and the
    /// layout skipped anything outside it, so `Б.А.У. - Гнида` came out as
    /// `..`. One map in twenty-five in an ordinary library carries such a
    /// title, and it is the artefact people post.
    #[test]
    fn a_cyrillic_title_is_drawn_rather_than_dropped() {
        let mut atlas = FontAtlas::new(None);
        let title = "Б.А.У. - Гнида";
        assert!(atlas.ensure_chars(title), "the atlas had to grow");
        for c in "БАУГнида".chars() {
            // The bundled face covers this alphabet, so every one of these
            // is the real letter and not the replacement mark standing in.
            assert!(atlas.font_for(c).is_some(), "no font has {c}");
            let g = atlas.glyph(c).unwrap_or_else(|| panic!("{c} is missing"));
            assert!(g.advance > 0.0 && g.aw > 0.0, "{c} rasterised to nothing");
        }
        // Each further letter adds width. Under the old array atlas every
        // one of them added exactly zero, which is how a title turned into
        // its punctuation.
        assert!(atlas.measure("Гн", 40.0) > atlas.measure("Г", 40.0));
        assert!(atlas.measure(title, 40.0) > atlas.measure("Б", 40.0));
    }

    /// Ensuring the same text twice must not rebuild: the rebuild is a full
    /// repack, and a caller that ensures per frame would otherwise pay it
    /// every frame of a render.
    #[test]
    fn ensuring_the_same_text_twice_changes_nothing() {
        let mut atlas = FontAtlas::new(None);
        assert!(!atlas.ensure_chars("SCORE 100%"), "ASCII is already there");
        assert!(atlas.ensure_chars("Гнида"));
        assert!(!atlas.ensure_chars("Гнида"), "second pass rebuilt anyway");
        let h = atlas.height;
        assert!(!atlas.ensure_chars(""), "empty text rebuilt the atlas");
        assert_eq!(atlas.height, h);
    }

    /// A character no font in the chain covers still occupies its place.
    /// Drawing nothing would silently shorten the title, which is the
    /// failure this whole change exists to end; a visible mark is the
    /// honest outcome.
    #[test]
    fn a_character_no_font_has_becomes_a_visible_mark() {
        let mut atlas = FontAtlas::new(None);
        // Japanese: the bundled face has no CJK, and the game's own
        // Japanese font is only present when the user's assets are.
        let title = "プロポーズ";
        atlas.ensure_chars(title);
        for c in title.chars() {
            let g = atlas.glyph(c).expect("no glyph at all");
            assert!(g.advance > 0.0, "{c} takes no width");
        }
        assert!(atlas.measure(title, 40.0) > 0.0);
    }

    /// And a caller that never ensured anything still gets something drawn
    /// rather than a string with holes in it.
    #[test]
    fn text_never_ensured_falls_back_instead_of_vanishing() {
        let atlas = FontAtlas::new(None);
        assert!(atlas.glyph('Ж').is_some(), "fell through to nothing");
        assert!(atlas.measure("ЖЖЖ", 40.0) > 0.0);
    }

    /// The string handed to the atlas has to contain every field the HUD
    /// actually draws, or the check passes and the render still loses
    /// characters.
    #[test]
    fn atlas_text_covers_every_drawn_field() {
        let (mut map, mut replay) = missed_note_at(1.0);
        map.meta.song_name = "Ж song".into();
        map.meta.title = "Ю title".into();
        map.meta.custom_difficulty_name = "Ф diff".into();
        map.meta.mappers = vec!["Э one".into(), "Я two".into()];
        replay.player_name = "Ц player".into();

        let text = atlas_text(&map, &replay);
        for c in "ЖЮФЭЯЦ".chars() {
            assert!(text.contains(c), "{c} was not collected");
        }
    }
}

/// Hits per combo-ring tier: the polygon gains a side every 8 streak hits
/// (triangle → octagon), verified frame-by-frame against game footage.
const RING_TIER: u32 = 8;
/// The fill animates toward the new progress over this long after a hit.
const RING_FILL_MS: f64 = 150.0;
/// After a miss the leftover fill drains to zero over this long.
const RING_DRAIN_MS: f64 = 250.0;
/// The shape wobbles this long when it gains a side (except becoming the
/// octagon), and a miss X marker lives this long.
const RING_WOBBLE_MS: f64 = 250.0;
/// Lifetime of the red X drawn on a missed note's cell.
const MISS_X_MS: f64 = 500.0;

/// The combo ring's shape state. The side count is **not** a pure function
/// of the current combo: a full ring (8 streak hits) adds a side, and each
/// miss removes one (min triangle) while the combo itself resets to 0,
/// verified in footage where a 35x heptagon dropped to a hexagon then a
/// pentagon over two misses, and "1x" kept counting inside the pentagon.
/// The octagon (reached at 40 streak on a clean run) renders full.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RingState {
    /// Post-miss floor the shape sits on (3..=8). Each miss lowers it by
    /// one side; only the streak formula raises the shape above it again
    /// (user-verified 16.07.2026: no time-based shrinking, as the footage's
    /// heptagon → two misses → pentagon is exactly −1 per miss).
    floor: u32,
    /// Current hit streak (== displayed combo).
    streak: u32,
}

impl RingState {
    fn new() -> RingState {
        RingState {
            floor: 3,
            streak: 0,
        }
    }

    fn on_hit(&mut self, _now_ms: f64) {
        self.streak += 1;
    }

    /// Registers a miss; returns the pre-miss fill so the drain animation
    /// can start from it.
    fn on_miss(&mut self, now_ms: f64) -> f32 {
        let fill = self.progress();
        // The shape drops exactly one side per miss, down to the triangle.
        self.floor = self.sides_at(now_ms).saturating_sub(1).max(3);
        self.streak = 0;
        fill
    }

    /// Displayed side count at `now_ms`. Growth always follows the pure
    /// combo formula ("same combo, same progress, up to 40"); the post-miss
    /// floor only holds the shape up, and decays a side per
    /// [`RING_SHRINK_STEP_MS`] while no hit has frozen it.
    fn sides_at(&self, _now_ms: f64) -> u32 {
        (3 + self.streak / RING_TIER).max(self.floor).min(8)
    }

    /// Target fill fraction of the outline. Only a true 40+ streak renders
    /// the ring full: a shape held up by the post-miss floor keeps its
    /// normal fill cycle.
    fn progress(&self) -> f32 {
        if self.streak >= 5 * RING_TIER {
            1.0
        } else {
            (self.streak % RING_TIER) as f32 / RING_TIER as f32
        }
    }
}

/// Height of a mod icon under the health bar, as a share of the frame's
/// short edge, and how far the row's middle sits below the old notation's
/// baseline (the icons are taller than the letters were, and must clear
/// the bar).
const MOD_ROW_SIZE: f32 = 0.048;
const MOD_ROW_DROP: f32 = 0.010;
/// Height of a mod icon in the results screen's Mods box, same measure.
const RESULTS_ICON_SIZE: f32 = 0.085;

/// One entry in the row of mods a run shows.
#[derive(Debug, PartialEq)]
enum ModMark {
    /// The game's own icon.
    Icon(Icon),
    /// The speed in the drawn notation, for a speed the game has no icon
    /// for.
    Speed,
    /// A mod the installation has no icon for, by name.
    Name(String),
}

/// What a run shows for its mods when the game's icons are at hand: its
/// speed first, then every other mod in the replay's order. `at_1x` keeps
/// the plain speed in (the results screen shows the `S` of an unmodded run,
/// the playfield shows nothing); `names` spells out a mod without an icon
/// instead of dropping it.
fn mod_marks(icons: &ModIcons, replay: &Replay, at_1x: bool, names: bool) -> Vec<ModMark> {
    let mut marks = Vec::new();
    if at_1x || (replay.speed - 1.0).abs() >= 0.005 {
        marks.push(
            match crate::mod_icons::speed_icon_name(replay.speed).and_then(|n| icons.get(n)) {
                Some(icon) => ModMark::Icon(icon),
                None => ModMark::Speed,
            },
        );
    }
    for name in crate::mods::icon_mods(replay) {
        match icons.get(&name) {
            Some(icon) => marks.push(ModMark::Icon(icon)),
            None if names => marks.push(ModMark::Name(name.trim_start_matches("mod_").replace('_', " ").to_uppercase())),
            None => {}
        }
    }
    marks
}

/// Draws `marks` as one row of icons `size` tall, centred on `cy`. `align`
/// says what `x` is (the row's left edge or its middle). A row wider than
/// `max_w` is shrunk to it, so a run with every mod on still fits its box.
#[allow(clippy::too_many_arguments)]
fn mod_row(b: &mut HudBuilder, marks: &[ModMark], x: f32, cy: f32, size: f32, align: Align, max_w: f32, speed: f32, col: [f32; 4]) {
    let start = b.verts.len();
    let gap = size * 0.10;
    // The drawn notation and the names are sized to the icons: their
    // letters come out as tall as the `S` of a speed icon.
    let px = size * 0.55;
    let mut pen = 0.0f32;
    for (i, mark) in marks.iter().enumerate() {
        if i > 0 {
            pen += gap;
        }
        match mark {
            ModMark::Icon(icon) => pen += b.icon(icon, pen, cy, size, col[3]),
            ModMark::Speed => {
                // Drawn about x = 0, then moved to the pen: the notation
                // lays itself out around a centre.
                let from = b.verts.len();
                if (speed - 1.0).abs() < 0.005 {
                    b.text("S", 0.0, cy + px * 0.36, px, Align::Center, col);
                } else {
                    speed_label(b, 0.0, cy + px * 0.30, px / 0.0163, speed, col);
                }
                let (lo, hi) = b.verts[from..]
                    .iter()
                    .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(v.pos[0]), hi.max(v.pos[0])));
                if lo <= hi {
                    for v in &mut b.verts[from..] {
                        v.pos[0] += pen + size * 0.12 - lo;
                    }
                    pen += hi - lo + size * 0.24;
                }
            }
            ModMark::Name(name) => {
                pen = b.text(name, pen + size * 0.06, cy + px * 0.36, px, Align::Left, col) + size * 0.06;
            }
        }
    }
    let scale = if pen > max_w && pen > 0.0 { max_w / pen } else { 1.0 };
    let width = pen * scale;
    let left = match align {
        Align::Left => x,
        Align::Center => x - width * 0.5,
        Align::Right => x - width,
    };
    for v in &mut b.verts[start..] {
        v.pos[0] = left + v.pos[0] * scale;
        v.pos[1] = cy + (v.pos[1] - cy) * scale;
    }
}

/// Colours of the speed step marks, indexed from the ± sign outward: the
/// mark next to the sign is green, then orange, then red (so 1.45x reads
/// red-yellow-green left to right, per the zoomed screenshot).
const SPEED_DOT_COLORS: [[u8; 3]; 3] = [
    [140, 200, 70], // green
    [235, 180, 60], // yellow/orange
    [225, 70, 60],  // red
];

/// Draw the speed-modifier notation centred at (`cx`, baseline `y`): "S",
/// step dots, and a +/- sign, or a slashed circle for unranked speeds.
fn speed_label(b: &mut HudBuilder, cx: f32, y: f32, refd: f32, speed: f32, col: [f32; 4]) {
    let px = refd * 0.0163;
    let close = |s: f32| (speed - s).abs() < 0.005;
    // (steps, upward?) for each ranked speed; 1.0x shows nothing.
    let ranked: Option<(usize, bool)> = if close(1.0) {
        return;
    } else if close(0.87) {
        Some((0, false))
    } else if close(0.8) {
        Some((1, false))
    } else if close(0.75) {
        Some((2, false))
    } else if close(1.15) {
        Some((0, true))
    } else if close(1.25) {
        Some((1, true))
    } else if close(1.35) {
        Some((2, true))
    } else if close(1.45) {
        Some((3, true))
    } else {
        None
    };

    let Some((steps, up)) = ranked else {
        // Unranked: a slashed circle.
        let r = px * 0.55;
        let cy = y - px * 0.35;
        let thick = (r * 0.22).max(1.5);
        let n = 20;
        for k in 0..n {
            let a0 = std::f32::consts::TAU * k as f32 / n as f32;
            let a1 = std::f32::consts::TAU * (k + 1) as f32 / n as f32;
            b.line(
                [cx + r * a0.cos(), cy + r * a0.sin()],
                [cx + r * a1.cos(), cy + r * a1.sin()],
                thick,
                col,
            );
        }
        let d = r * std::f32::consts::FRAC_1_SQRT_2;
        b.line([cx - d, cy - d], [cx + d, cy + d], thick, col);
        return;
    };

    let sign = if up { "+" } else { "-" };
    let dot = (px * 0.16).max(1.5);
    // Above 1x each step is a "<"-shaped triple of dots (a middle dot with
    // an upper and lower dot one stride to its right), and consecutive steps
    // interlock (a step's outer dots share the column of the next step's
    // middle dot), reading like dotted pluses. Below 1x a step is a single
    // dot. Colours run green→orange→red outward from the sign (so 1.45x is
    // red, yellow, green left to right).
    let stride = dot * 1.8;
    let marks_w = if up {
        steps as f32 * stride + dot
    } else {
        steps as f32 * (dot * 2.2)
    };
    let total = b.atlas.measure("S", px) + px * 0.10 + marks_w + b.atlas.measure(sign, px);
    let mut x = cx - total * 0.5;
    x = b.text("S", x, y, px, Align::Left, col) + px * 0.10;
    let mid_y = y - px * 0.30;
    for i in 0..steps {
        let c = srgb8_to_linear(SPEED_DOT_COLORS[(steps - 1 - i).min(2)], col[3]);
        if up {
            let mx = x + i as f32 * stride;
            b.rect(mx, mid_y, dot, dot, c);
            b.rect(mx + stride, mid_y - stride, dot, dot, c);
            b.rect(mx + stride, mid_y + stride, dot, dot, c);
        } else {
            b.rect(x + i as f32 * dot * 2.2, mid_y, dot, dot, c);
        }
    }
    b.text(sign, x + marks_w, y, px, Align::Left, col);
}

/// Converts a .NET tick timestamp (100ns units since 0001-01-01) to a
/// `MM/DD/YYYY HH:MM:SS` string, as the results screen shows.
fn format_ticks(ticks: i64) -> String {
    const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
    let secs = (ticks - UNIX_EPOCH_TICKS) / 10_000_000;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}:{:02}",
        m,
        d,
        y,
        tod / 3600,
        (tod / 60) % 60,
        tod % 60
    )
}

/// Health-graph line colour by health level (green → orange → red), as the
/// results screen colours its curve.
fn health_color(h: f32) -> [u8; 3] {
    if h > 0.6 {
        [80, 200, 120]
    } else if h > 0.3 {
        [235, 180, 60]
    } else {
        [225, 90, 60]
    }
}

/// Which portion of the results screen [`build_results`] emits. A single
/// run renders [`ResultsPart::Full`]; a ghost race shares one map header
/// across the frame and stacks each racer's numbers into a half-width
/// [`ResultsPart::Side`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResultsPart {
    /// Everything: the classic single-player layout.
    Full,
    /// Only the shared map header (title/subtitle/mapper next to the cover).
    Header,
    /// One racer's half: played-by line, grade, statistics, graph, mods.
    Side,
}

/// Build the results screen shown after a finish or fail: title block,
/// big grade, statistics with dotted leaders, health graph and mods box.
/// The blurred-cover background and the cover image itself are drawn by the
/// renderer (textured quads); this emits the text/line geometry over them.
#[allow(clippy::too_many_arguments)]
pub fn build_results(
    atlas: &FontAtlas,
    replay: &Replay,
    map: &Map,
    stats: &HudStats,
    width: u32,
    height: u32,
    icons: &ModIcons,
    part: ResultsPart,
    // Portrait frames stack the blocks under a smaller (always square)
    // cover; fonts and strides reference the short edge so they match the
    // landscape look at the same output width. Decided by the caller from
    // the OUTPUT frame, never from a ghost-split half.
    portrait: bool,
) -> Vec<HudVertex> {
    let mut b = HudBuilder::new(atlas);
    let (w, h) = (width as f32, height as f32);
    let fr = w.min(h);
    let white = srgb8_to_linear([240, 240, 245], 1.0);
    let green = srgb8_to_linear([60, 220, 90], 1.0);
    let line_col = srgb8_to_linear([120, 120, 126], 0.55);

    // --- Title block (right of the cover, drawn by the renderer) ---------
    if part != ResultsPart::Side {
        let tx = if portrait { w * 0.38 } else { w * 0.227 };
        let title_y = if portrait { h * 0.075 } else { h * 0.082 };
        let title_px = fr * 0.037;
        let fit = ((w * 0.95 - tx) / atlas.measure(&map.meta.song_name, title_px)).min(1.0);
        b.text(
            &map.meta.song_name,
            tx,
            title_y,
            title_px * fit,
            Align::Left,
            white,
        );
        // The green line under the song is the DIFFICULTY, not the title:
        // the map's custom name when set, else the standard tier name.
        let diff = if !map.meta.custom_difficulty_name.is_empty() {
            map.meta.custom_difficulty_name.clone()
        } else {
            match map.meta.difficulty {
                1 => "Easy",
                2 => "Medium",
                3 => "Hard",
                4 => "LOGIC?",
                5 => "Tasukete",
                _ => "N/A",
            }
            .to_string()
        };
        b.text(
            &format!("< {diff} >"),
            tx,
            if portrait { h * 0.105 } else { h * 0.117 },
            fr * 0.026,
            Align::Left,
            green,
        );
        if !map.meta.mappers.is_empty() {
            b.text(
                &format!("by {}", map.meta.mappers.join(", ")),
                tx,
                if portrait { h * 0.130 } else { h * 0.152 },
                fr * 0.024,
                Align::Left,
                white,
            );
        }
    }
    if part == ResultsPart::Header {
        return b.verts;
    }

    let played = format!(
        "Played by {} on {}",
        replay.player_name,
        format_ticks(replay.timestamp_ticks)
    );
    let failed = replay.failed();
    // A failed run is graded F whatever it scored, so the accuracy grade
    // is not consulted at all here.
    let grade = if failed { Grade::F } else { stats.grade };
    let (glabel, gcol) = (grade.label(), grade.color());
    match part {
        ResultsPart::Full => {
            if portrait {
                // Under the cover block, full width (no clipping).
                b.text(&played, w * 0.05, h * 0.225, fr * 0.026, Align::Left, white);
                b.text(
                    glabel,
                    w * 0.85,
                    h * 0.185,
                    fr * 0.13,
                    Align::Center,
                    srgb8_to_linear(gcol, 1.0),
                );
            } else {
                b.text(&played, w * 0.227, h * 0.34, fr * 0.026, Align::Left, white);
                // Big grade, top right.
                b.text(
                    glabel,
                    w * 0.895,
                    h * 0.26,
                    fr * 0.13,
                    Align::Center,
                    srgb8_to_linear(gcol, 1.0),
                );
            }
        }
        ResultsPart::Side => {
            // Compact strip between the shared header and the statistics.
            b.text(&played, w * 0.038, h * 0.39, h * 0.022, Align::Left, white);
            b.text(
                glabel,
                w * 0.92,
                h * 0.415,
                h * 0.085,
                Align::Center,
                srgb8_to_linear(gcol, 1.0),
            );
        }
        ResultsPart::Header => unreachable!(),
    }

    // --- Statistics with dotted leaders ----------------------------------
    let stats_title_y = if portrait { h * 0.29 } else { h * 0.43 };
    b.text(
        "Statistics",
        w * 0.032,
        stats_title_y,
        fr * 0.028,
        Align::Left,
        white,
    );
    let label_px = fr * 0.0225;
    let mut rows: Vec<(String, String)> = vec![
        ("Score".into(), thousands(stats.score)),
        ("Accuracy".into(), format!("{:.2}%", stats.accuracy_pct)),
        ("Hits".into(), stats.hits.to_string()),
        ("Misses".into(), stats.misses.to_string()),
        ("RP".into(), format!("{:.0}", replay.points)),
    ];
    if failed {
        rows.push(("Fail Time".into(), clock(replay.fail_time_ms as f64)));
    }
    let (lx, rx) = (w * 0.038, w * 0.475);
    let mut y = if portrait { h * 0.325 } else { h * 0.492 };
    for (label, value) in &rows {
        b.text(label, lx, y, label_px, Align::Left, white);
        b.text(value, rx, y, label_px, Align::Right, white);
        let line_a = lx + atlas.measure(label, label_px) + w * 0.012;
        let line_b = rx - atlas.measure(value, label_px) - w * 0.012;
        if line_b > line_a {
            b.line(
                [line_a, y - label_px * 0.30],
                [line_b, y - label_px * 0.30],
                (fr * 0.0022).max(1.0),
                line_col,
            );
        }
        y += fr * 0.063;
    }

    // --- Health graph ------------------------------------------------------
    b.text(
        "Health Graph",
        w * 0.515,
        stats_title_y,
        fr * 0.028,
        Align::Left,
        white,
    );
    let (gx0, gx1) = (w * 0.53, w * 0.965);
    let (gy0, gy1) = if portrait {
        (h * 0.325, h * 0.325 + fr * 0.145)
    } else {
        (h * 0.50, h * 0.645)
    };
    let end_ms = if failed {
        replay.fail_time_ms as f64
    } else {
        replay.length_ms()
    }
    .max(1.0);
    b.text(
        "00:00",
        gx0,
        gy0 - fr * 0.014,
        fr * 0.02,
        Align::Left,
        white,
    );
    b.text(
        &clock(end_ms),
        gx1,
        gy0 - fr * 0.014,
        fr * 0.02,
        Align::Right,
        white,
    );
    let steps = 240;
    let mut prev: Option<([f32; 2], f32)> = None;
    for k in 0..=steps {
        let t = end_ms * k as f64 / steps as f64;
        let hp = health_at(replay, t).clamp(0.0, 1.0);
        let p = [
            gx0 + (gx1 - gx0) * k as f32 / steps as f32,
            gy1 - (gy1 - gy0) * hp,
        ];
        if let Some((q, qhp)) = prev {
            b.line(
                q,
                p,
                (fr * 0.0022).max(1.0),
                srgb8_to_linear(health_color(qhp.min(hp)), 1.0),
            );
        }
        prev = Some((p, hp));
    }

    // --- Mods box -----------------------------------------------------------
    let mods_title_y = if portrait { h * 0.52 } else { h * 0.70 };
    let my = if portrait { h * 0.565 } else { h * 0.775 };
    b.text(
        "Mods",
        w * 0.515,
        mods_title_y,
        fr * 0.028,
        Align::Left,
        white,
    );
    if !icons.is_empty() {
        // The game's icons: the speed (its plain `S` at 1.0x too), then
        // every other mod, in one row under the title.
        let marks = mod_marks(icons, replay, true, true);
        let x = w * 0.527;
        mod_row(&mut b, &marks, x, my, fr * RESULTS_ICON_SIZE, Align::Left, w * 0.975 - x, replay.speed, white);
        return b.verts;
    }
    // Without them: the drawn speed notation and the mods by name. The
    // results screen shows the speed letter even at 1.0x.
    if (replay.speed - 1.0).abs() < 0.005 {
        b.text("S", w * 0.545, my, fr * 0.032, Align::Center, white);
    } else {
        speed_label(&mut b, w * 0.545, my, fr * 1.6, replay.speed, white);
    }
    if !replay.mods.is_empty() && replay.mods != "[]" {
        let mods = replay
            .mods
            .trim_matches(['[', ']'])
            .replace(['"', ' '], "")
            .replace("mod_", "")
            .replace(',', "  ")
            .to_uppercase();
        // At half width the speed notation reaches further into the box.
        let mx = if part == ResultsPart::Side {
            w * 0.63
        } else {
            w * 0.58
        };
        b.text(&mods, mx, my, fr * 0.026, Align::Left, white);
    }

    b.verts
}

/// Where the score card places its cover (x0, y0, size): top-left on
/// landscape cards, centred up top on square/portrait ones. Shared with
/// the renderer, which draws the cover quad itself.
pub fn card_cover_rect(width: u32, height: u32) -> (f32, f32, f32) {
    let (w, h) = (width as f32, height as f32);
    let aspect = w / h;
    if aspect > 1.4 {
        (w * 0.033, h * 0.075, h * 0.35)
    } else if aspect < 0.8 {
        let size = w * 0.42;
        ((w - size) * 0.5, h * 0.045, size)
    } else {
        // Square: small cover top-left, title beside it.
        (w * 0.05, h * 0.05, h * 0.24)
    }
}

/// Builds the shareable score-card overlay (title block, grade and a
/// roomy stat spread), the Discord-embed companion to a full video, in
/// several aspect ratios: landscape reads left-to-right, square and
/// portrait (Shorts/TikTok) stack everything centred. The cover quad and
/// background are drawn by the renderer.
pub fn build_card(
    atlas: &FontAtlas,
    replay: &Replay,
    map: &Map,
    stats: &HudStats,
    cfg: &crate::config::SkinConfig,
    width: u32,
    height: u32,
) -> Vec<HudVertex> {
    let mut b = HudBuilder::new(atlas);
    let (w, h) = (width as f32, height as f32);
    let ink = srgb8_to_linear(cfg.interface_text_color, 1.0);
    let muted = srgb8_to_linear(cfg.interface_text_color, 0.55);
    let green = srgb8_to_linear([60, 220, 90], 1.0);

    let diff = if !map.meta.custom_difficulty_name.is_empty() {
        map.meta.custom_difficulty_name.clone()
    } else {
        match map.meta.difficulty {
            1 => "Easy",
            2 => "Medium",
            3 => "Hard",
            4 => "LOGIC?",
            5 => "Tasukete",
            _ => "N/A",
        }
        .to_string()
    };
    let failed = replay.failed();
    // A failed run is graded F whatever it scored, so the accuracy grade
    // is not consulted at all here.
    let grade = if failed { Grade::F } else { stats.grade };
    let (glabel, gcol) = (grade.label(), grade.color());
    let grade_col = srgb8_to_linear(gcol, 1.0);
    let acc = {
        let s = format!("{:.2}", stats.accuracy_pct);
        format!("{}%", s.trim_end_matches('0').trim_end_matches('.'))
    };
    let mut cells: Vec<(String, String)> = vec![
        ("HITS".into(), stats.hits.to_string()),
        ("MISSES".into(), stats.misses.to_string()),
        ("SPEED".into(), format!("{:.2}x", replay.speed)),
    ];
    if failed {
        cells.push(("FAILED AT".into(), clock(replay.fail_time_ms as f64)));
    } else if replay.points > 0.0 {
        cells.push(("RP".into(), format!("{:.0}", replay.points)));
    }

    if w / h > 1.4 {
        // --- Landscape: cover left, text beside it, stats spread wide ---
        let tx = w * 0.25;
        let title_px = h * 0.073;
        let fit = (w * 0.53 / atlas.measure(&map.meta.song_name, title_px)).min(1.0);
        b.text(
            &map.meta.song_name,
            tx,
            h * 0.155,
            title_px * fit,
            Align::Left,
            ink,
        );
        b.text(
            &format!("< {diff} >"),
            tx,
            h * 0.235,
            h * 0.045,
            Align::Left,
            green,
        );
        if !map.meta.mappers.is_empty() {
            b.text(
                &format!("by {}", map.meta.mappers.join(", ")),
                tx,
                h * 0.30,
                h * 0.038,
                Align::Left,
                muted,
            );
        }
        b.text(
            &replay.player_name,
            tx,
            h * 0.40,
            h * 0.055,
            Align::Left,
            ink,
        );
        b.text(
            glabel,
            w * 0.90,
            h * 0.33,
            h * 0.27,
            Align::Center,
            grade_col,
        );

        b.text(
            "ACCURACY",
            w * 0.06,
            h * 0.60,
            h * 0.034,
            Align::Left,
            muted,
        );
        b.text(&acc, w * 0.06, h * 0.725, h * 0.115, Align::Left, ink);
        b.text("SCORE", w * 0.52, h * 0.60, h * 0.034, Align::Left, muted);
        b.text(
            &thousands(stats.score),
            w * 0.52,
            h * 0.725,
            h * 0.115,
            Align::Left,
            ink,
        );

        let (left, right) = (w * 0.06, w * 0.80);
        for (i, (label, value)) in cells.iter().enumerate() {
            let x = left + (right - left) * i as f32 / (cells.len() - 1).max(1) as f32;
            b.text(label, x, h * 0.845, h * 0.030, Align::Left, muted);
            b.text(value, x, h * 0.935, h * 0.062, Align::Left, ink);
        }
        b.text(
            "rhythr",
            w * 0.985 - atlas.measure("rhythr", h * 0.028),
            h * 0.09,
            h * 0.028,
            Align::Left,
            muted,
        );
    } else if w / h >= 0.8 {
        // --- Square: landscape-style head, stats centred below ----------
        let (cx0, _, csize) = card_cover_rect(width, height);
        let tx = cx0 + csize + w * 0.05;
        let title_px = w * 0.045;
        let fit = ((w * 0.95 - tx) / atlas.measure(&map.meta.song_name, title_px)).min(1.0);
        b.text(
            &map.meta.song_name,
            tx,
            h * 0.115,
            title_px * fit,
            Align::Left,
            ink,
        );
        b.text(
            &format!("< {diff} >"),
            tx,
            h * 0.175,
            w * 0.032,
            Align::Left,
            green,
        );
        if !map.meta.mappers.is_empty() {
            b.text(
                &format!("by {}", map.meta.mappers.join(", ")),
                tx,
                h * 0.225,
                w * 0.027,
                Align::Left,
                muted,
            );
        }
        b.text(
            &replay.player_name,
            tx,
            h * 0.29,
            w * 0.038,
            Align::Left,
            ink,
        );

        b.text(
            glabel,
            w * 0.5,
            h * 0.545,
            w * 0.20,
            Align::Center,
            grade_col,
        );
        b.text(
            "ACCURACY",
            w * 0.28,
            h * 0.655,
            w * 0.026,
            Align::Center,
            muted,
        );
        b.text(
            "SCORE",
            w * 0.72,
            h * 0.655,
            w * 0.026,
            Align::Center,
            muted,
        );
        b.text(&acc, w * 0.28, h * 0.735, w * 0.062, Align::Center, ink);
        b.text(
            &thousands(stats.score),
            w * 0.72,
            h * 0.735,
            w * 0.062,
            Align::Center,
            ink,
        );
        for (i, (label, value)) in cells.iter().enumerate() {
            let x = w * (0.5 + (i as f32 - (cells.len() - 1) as f32 * 0.5) * 0.26);
            b.text(label, x, h * 0.845, w * 0.022, Align::Center, muted);
            b.text(value, x, h * 0.905, w * 0.044, Align::Center, ink);
        }
        b.text(
            "rhythr",
            w * 0.97 - atlas.measure("rhythr", w * 0.024),
            h * 0.97,
            w * 0.024,
            Align::Left,
            muted,
        );
    } else {
        // --- Portrait (Shorts/TikTok): everything stacked and centred ---
        let portrait = true;
        let (_, cy0, csize) = card_cover_rect(width, height);
        let cx = w * 0.5;
        // Text sizes hang off the WIDTH here so both 1:1 and 9:16 read well.
        let mut y = cy0 + csize + w * 0.10;
        let title_px = w * 0.062;
        let fit = (w * 0.9 / atlas.measure(&map.meta.song_name, title_px)).min(1.0);
        b.text(
            &map.meta.song_name,
            cx,
            y,
            title_px * fit,
            Align::Center,
            ink,
        );
        y += w * 0.055;
        b.text(
            &format!("< {diff} >"),
            cx,
            y,
            w * 0.036,
            Align::Center,
            green,
        );
        if !map.meta.mappers.is_empty() {
            y += w * 0.045;
            b.text(
                &format!("by {}", map.meta.mappers.join(", ")),
                cx,
                y,
                w * 0.030,
                Align::Center,
                muted,
            );
        }
        y += w * 0.075;
        b.text(&replay.player_name, cx, y, w * 0.045, Align::Center, ink);

        // Grade centred, then the headline pair side by side.
        y += if portrait { w * 0.30 } else { w * 0.21 };
        b.text(
            glabel,
            cx,
            y,
            if portrait { w * 0.22 } else { w * 0.17 },
            Align::Center,
            grade_col,
        );
        y += if portrait { w * 0.17 } else { w * 0.12 };
        b.text("ACCURACY", w * 0.28, y, w * 0.026, Align::Center, muted);
        b.text("SCORE", w * 0.72, y, w * 0.026, Align::Center, muted);
        y += w * 0.075;
        b.text(&acc, w * 0.28, y, w * 0.068, Align::Center, ink);
        b.text(
            &thousands(stats.score),
            w * 0.72,
            y,
            w * 0.068,
            Align::Center,
            ink,
        );

        // Secondary cells as a centred row (or 2x2 on portrait).
        y += w * 0.115;
        if portrait && cells.len() == 4 {
            for (i, (label, value)) in cells.iter().enumerate() {
                let x = if i % 2 == 0 { w * 0.28 } else { w * 0.72 };
                let yy = y + (i / 2) as f32 * w * 0.155;
                b.text(label, x, yy, w * 0.024, Align::Center, muted);
                b.text(value, x, yy + w * 0.062, w * 0.048, Align::Center, ink);
            }
        } else {
            for (i, (label, value)) in cells.iter().enumerate() {
                let x = w * (0.5 + (i as f32 - (cells.len() - 1) as f32 * 0.5) * 0.28);
                b.text(label, x, y, w * 0.024, Align::Center, muted);
                b.text(value, x, y + w * 0.062, w * 0.048, Align::Center, ink);
            }
        }
        b.text(
            "rhythr",
            w * 0.97 - atlas.measure("rhythr", w * 0.024),
            h - w * 0.03,
            w * 0.024,
            Align::Left,
            muted,
        );
    }

    b.verts
}

/// How long a hit stays visible in the meters.
const METER_FADE_MS: f64 = 3000.0;
/// Soft pop-in duration for a new tick/dot.
const METER_POP_MS: f64 = 130.0;

/// Envelope for a hit of the given age: quick eased rise, gentle quadratic
/// fall. That is the difference between ticks snapping in and gliding in.
fn meter_envelope(age_ms: f64) -> f32 {
    let rise = (age_ms / METER_POP_MS).clamp(0.0, 1.0) as f32;
    let rise = rise * rise * (3.0 - 2.0 * rise); // smoothstep
    let fall = (1.0 - age_ms / METER_FADE_MS).clamp(0.0, 1.0) as f32;
    rise * fall * fall
}

/// Colour ramp for an error fraction 0..1: green → yellow → red (sRGB in,
/// linear out via the usual HUD conversion).
fn meter_color(frac: f32, alpha: f32) -> [f32; 4] {
    let f = frac.clamp(0.0, 1.0);
    let (r, g, b) = if f < 0.5 {
        let k = f / 0.5;
        (
            80.0 + (240.0 - 80.0) * k,
            230.0 - 20.0 * k,
            120.0 - 40.0 * k,
        )
    } else {
        let k = (f - 0.5) / 0.5;
        (240.0, 210.0 - 130.0 * k, 80.0)
    };
    srgb8_to_linear([r as u8, g as u8, b as u8], alpha)
}

/// The optional danser-style meters: a timing bar (early ← → late over the
/// run's own hit window, which scales with its speed mod) and an aim scatter (cursor offset from the note
/// centre, a note spanning ±0.5 grid cells). Both fade each hit over
/// [`METER_FADE_MS`] and follow user-set position/scale/alpha.
fn draw_error_meters(
    b: &mut HudBuilder,
    cfg: &crate::config::SkinConfig,
    state: &HudState,
    t: f64,
    w: f32,
    h: f32,
) {
    let em = cfg.hud.error_meter;
    let am = cfg.hud.aim_meter;
    if !em.enabled && !am.enabled {
        return;
    }
    let hits = state.hits_until(t);
    let recent = || {
        hits.iter()
            .rev()
            .take_while(move |d| t - d.hit_ms < METER_FADE_MS)
    };

    // Accent in the side's cursor colour so a ghost-split's bars read as
    // belonging to their player.
    let accent = srgb8_to_linear(
        [
            (cfg.cursor_color[0] * 255.0) as u8,
            (cfg.cursor_color[1] * 255.0) as u8,
            (cfg.cursor_color[2] * 255.0) as u8,
        ],
        0.9,
    );
    // Meter chrome (tracks, frames, crosshairs) must survive any skin:
    // light grey vanishes on light backgrounds, so flip to near-black at
    // strong opacity when the background is bright.
    let bg = cfg.background_color;
    let light_bg = 0.299 * bg[0] + 0.587 * bg[1] + 0.114 * bg[2] > 0.55;
    let chrome: [u8; 3] = if light_bg {
        [12, 13, 16]
    } else {
        [225, 228, 235]
    };
    let chrome_boost = if light_bg { 4.0f32 } else { 1.0 };
    if em.enabled {
        // One-sided: hits can only ever be late (the hitbox arms at the
        // note's time, verified across 6k reference hits, min error 0.0),
        // so the bar runs 0 → +80 ms with the anchor on the left.
        let (cx, cy) = (em.x * w, em.y * h);
        let halfw = h * 0.16 * em.scale;
        let (x0, bar_w) = (cx - halfw, halfw * 2.0);
        let bar_h = (h * 0.0028 * em.scale).max(1.5);
        let tick_h = (h * 0.016 * em.scale).max(6.0);
        let tick_w = (h * 0.0055 * em.scale).max(4.0);
        b.rect(
            x0,
            cy - bar_h * 0.5,
            bar_w,
            bar_h,
            srgb8_to_linear(chrome, (0.14 * chrome_boost).min(0.55) * em.alpha),
        );
        // "0 ms" anchor in the accent colour.
        b.rect(
            x0 - 1.0,
            cy - tick_h * 0.75,
            2.0,
            tick_h * 1.5,
            [accent[0], accent[1], accent[2], accent[3] * em.alpha],
        );
        for d in recent() {
            let age = t - d.hit_ms;
            let env = meter_envelope(age);
            let frac = (d.err_ms / state.window_ms) as f32;
            let x = x0 + frac.clamp(0.0, 1.0) * bar_w;
            let col = meter_color(frac, env * em.alpha);
            // Short and chunky: easier to read than the taller hairlines.
            let th = tick_h * 0.5 * (0.55 + 0.45 * (age / METER_POP_MS).clamp(0.0, 1.0) as f32);
            b.rect(x - tick_w * 0.5, cy - th * 0.5, tick_w, th, col);
        }
        // Rolling average marker (last 20 hits), gliding to each new value
        // instead of snapping when a hit lands.
        let window_avg = |skip: usize| -> Option<f32> {
            let vals: Vec<f64> = hits
                .iter()
                .rev()
                .skip(skip)
                .take(20)
                .map(|d| d.err_ms)
                .collect();
            (!vals.is_empty())
                .then(|| (vals.iter().sum::<f64>() / vals.len() as f64 / state.window_ms) as f32)
        };
        if let Some(now_avg) = window_avg(0) {
            let prev_avg = window_avg(1).unwrap_or(now_avg);
            let since_last = hits.last().map(|d| t - d.hit_ms).unwrap_or(f64::MAX);
            let k = (since_last / 250.0).clamp(0.0, 1.0) as f32;
            let k = k * k * (3.0 - 2.0 * k);
            let avg = prev_avg + (now_avg - prev_avg) * k;
            let x = x0 + avg.clamp(0.0, 1.0) * bar_w;
            b.rect(
                x - 1.5,
                cy + tick_h * 0.75,
                3.0,
                (h * 0.006 * em.scale).max(3.0),
                [accent[0], accent[1], accent[2], accent[3] * em.alpha],
            );
        }
    }

    if am.enabled {
        let (cx, cy) = (am.x * w, am.y * h);
        let half = h * 0.065 * am.scale;
        // Bright enough to actually see at full opacity.
        let line = srgb8_to_linear(chrome, (0.28 * chrome_boost).min(0.8) * am.alpha);
        let t_px = (h * 0.0042 * am.scale).max(3.5);
        // Square frame (the note's shape) + crosshair.
        b.rect(cx - half, cy - half, half * 2.0, t_px, line);
        b.rect(cx - half, cy + half - t_px, half * 2.0, t_px, line);
        b.rect(cx - half, cy - half, t_px, half * 2.0, line);
        b.rect(cx + half - t_px, cy - half, t_px, half * 2.0, line);
        let cross = (t_px * 0.7).max(1.5);
        b.rect(cx - half, cy - cross * 0.5, half * 2.0, cross, line);
        b.rect(cx - cross * 0.5, cy - half, cross, half * 2.0, line);
        // A hit dead-centre lands on the crosshair; the frame edge is the
        // note's edge (±0.5 cells) plus a little margin.
        const RANGE: f32 = 0.6;
        for d in recent() {
            let age = t - d.hit_ms;
            let env = meter_envelope(age);
            let ox = (d.off_x / RANGE).clamp(-1.0, 1.0) * half;
            // World +y is up; screen +y is down.
            let oy = (-d.off_y / RANGE).clamp(-1.0, 1.0) * half;
            let r = (d.off_x * d.off_x + d.off_y * d.off_y).sqrt() / 0.5;
            let dot = (h * 0.004 * am.scale).max(2.5)
                * (0.6 + 0.4 * (age / METER_POP_MS).clamp(0.0, 1.0) as f32);
            let col = meter_color(r, env * am.alpha);
            b.rect(cx + ox - dot * 0.5, cy + oy - dot * 0.5, dot, dot, col);
        }
    }
}

/// Draw the combo ring: a polygon whose side count is the stateful tier
/// (see [`RingState`]), whose outline fills clockwise from the top vertex.
/// The fill runs to its new value over ~150 ms after each hit, drains to
/// zero over ~250 ms after a miss, and the shape wobbles briefly when it
/// gains a side, except when it becomes the octagon, matching the game.
fn combo_ring(
    b: &mut HudBuilder,
    cx: f32,
    cy: f32,
    radius: f32,
    stats: &HudStats,
    color: [f32; 4],
) {
    let combo = stats.combo;
    let sides = stats.ring_sides;
    let target = stats.ring_progress;
    let changed_shape = combo > 0 && combo.is_multiple_of(RING_TIER);
    let progress = if sides >= 8 {
        1.0
    } else if combo == 0 && stats.ms_since_miss < RING_DRAIN_MS {
        // Leftover fill drains away after a miss.
        let t = (stats.ms_since_miss / RING_DRAIN_MS).clamp(0.0, 1.0) as f32;
        stats.ring_fill_at_miss * (1.0 - t)
    } else {
        // Fill animates from the pre-hit value; a fresh shape starts empty.
        let prev = if combo == 0 || changed_shape {
            0.0
        } else {
            ((combo - 1) % RING_TIER) as f32 / RING_TIER as f32
        };
        let t = (stats.ms_since_hit / RING_FILL_MS).clamp(0.0, 1.0) as f32;
        prev + (target - prev) * t
    };
    // Brief rotational wobble on a gained side (not when becoming the octagon).
    let wobble = if changed_shape && sides < 8 && stats.ms_since_hit < RING_WOBBLE_MS {
        let p = (stats.ms_since_hit / RING_WOBBLE_MS).clamp(0.0, 1.0) as f32;
        (p * std::f32::consts::PI * 3.0).sin() * (1.0 - p) * 0.12
    } else {
        0.0
    };

    let thick = (radius * 0.13).max(2.0);
    let n = sides as usize;
    // Pointy-top polygon: first vertex straight up; fill runs clockwise.
    let vert = |k: f32| -> [f32; 2] {
        let a = -std::f32::consts::FRAC_PI_2 + wobble + std::f32::consts::TAU * k / (n as f32);
        [cx + radius * a.cos(), cy + radius * a.sin()]
    };
    let lerp2 =
        |a: [f32; 2], c: [f32; 2], t: f32| [a[0] + (c[0] - a[0]) * t, a[1] + (c[1] - a[1]) * t];
    // Extends a segment by half the stroke width at each requested end so
    // adjacent edges join without gaps or spurs at the corners.
    let extend = |a: [f32; 2], c: [f32; 2], head: bool, tail: bool| -> ([f32; 2], [f32; 2]) {
        let (dx, dy) = (c[0] - a[0], c[1] - a[1]);
        let len = (dx * dx + dy * dy).sqrt().max(1e-3);
        let (ux, uy) = (dx / len * thick * 0.5, dy / len * thick * 0.5);
        (
            if head { [a[0] - ux, a[1] - uy] } else { a },
            if tail { [c[0] + ux, c[1] + uy] } else { c },
        )
    };
    let faint = [color[0], color[1], color[2], color[3] * 0.06];
    for k in 0..n {
        let (a, c) = extend(vert(k as f32), vert(k as f32 + 1.0), true, true);
        b.line(a, c, thick, faint);
    }
    // Bright fill: whole edges plus a partial edge, continuous around the
    // rim. The partial end interpolates ALONG THE EDGE (not by angle: an
    // angular point sits on the circumcircle and would jut outside the line).
    let fill_edges = progress.clamp(0.0, 1.0) * n as f32;
    let whole = fill_edges.floor() as usize;
    for k in 0..whole.min(n) {
        let (a, c) = extend(vert(k as f32), vert(k as f32 + 1.0), true, true);
        b.line(a, c, thick, color);
    }
    let part = fill_edges - whole as f32;
    if part > 1e-3 && whole < n {
        let (v0, v1) = (vert(whole as f32), vert(whole as f32 + 1.0));
        let end = lerp2(v0, v1, part);
        let (a, c) = extend(v0, end, true, false);
        b.line(a, c, thick, color);
    }
    // Centre "{combo}x", shrunk when a long number would overflow the ring.
    let txt = format!("{combo}x");
    let mut px = radius * 0.55;
    let max_w = radius * 1.3;
    let w = b.atlas.measure(&txt, px);
    if w > max_w {
        px *= max_w / w;
    }
    b.text(
        &txt,
        cx,
        cy + px * 0.36,
        px,
        Align::Center,
        [1.0, 1.0, 1.0, 1.0],
    );
}

// ---------------------------------------------------------------------------
// Racing delta (ghost races): the live score gap at the split seam.

/// Everything the live racing-delta widget needs for one frame. The
/// headline number is note-synchronized and eased by the caller (it rolls
/// toward the target instead of jumping); the per-side stats feed the
/// accuracy line and fail badges.
pub struct RaceDeltaInput {
    pub main: HudStats,
    pub ghost: HudStats,
    /// Displayed score gap: positive = main/left leads.
    pub delta: i64,
    /// Cursor colours per side (`[main, ghost]`, 0..1 sRGB): the leader's
    /// colour tints the number, arrow and bar.
    pub colors: [[f32; 3]; 2],
    /// Side is past its fail time: its number froze, badge it.
    pub failed: [bool; 2],
    /// Tournament-bar fill, -1..1 (positive = main/left leads), already
    /// eased over a short trailing window by the caller.
    pub bar: f32,
}

/// The widget's accuracy gap: difference of the two DISPLAYED (2dp)
/// accuracies, so it can never contradict the side HUDs by a rounding
/// step.
fn race_acc_gap(main_pct: f32, ghost_pct: f32) -> f64 {
    let shown = |v: f32| format!("{v:.2}").parse::<f64>().unwrap_or(f64::from(v));
    shown(main_pct) - shown(ghost_pct)
}

/// Formats the score gap and names the leader: `1` main (left), `-1` ghost,
/// `0` dead heat.
fn race_delta_text(delta: i64) -> (String, i8) {
    let text = if delta > 0 {
        format!("+{}", thousands(delta))
    } else {
        thousands(delta)
    };
    (text, delta.signum() as i8)
}

/// Builds the live racing-delta widget in FULL-frame pixels (it sits at the
/// split seam, not inside one side's viewport). Styled like the game's stat
/// panels: grey uppercase label, big value in the interface font, with the
/// value and lead arrow tinted in the leading player's cursor colour.
/// The Autoplay ticker: a dark band with the text, moving left to right
/// across the top of the frame and wrapping, drawn twice half a pass apart
/// so the frame always shows text. Full-frame pixels, appended last.
pub fn build_ticker(atlas: &FontAtlas, text: &str, song_time_ms: f64, width: u32, height: u32) -> Vec<HudVertex> {
    use crate::autoplay::ticker::{x_offset, HEIGHT_FRAC, PASS_SECS, TOP_FRAC};
    let (w, h) = (width as f32, height as f32);
    let px = (HEIGHT_FRAC * h).max(8.0);
    let pad = px * 0.6;
    let band_w = atlas.measure(text, px) + 2.0 * pad;
    let band_h = px * 1.8;
    let y0 = TOP_FRAC * h;
    let mut b = HudBuilder::new(atlas);
    let half = PASS_SECS * 500.0;
    for x in [x_offset(song_time_ms, band_w, w), x_offset(song_time_ms + half, band_w, w)] {
        b.rect(x, y0, band_w, band_h, [0.0, 0.0, 0.0, 0.35]);
        b.text(text, x + pad, y0 + band_h * 0.72, px, Align::Left, [1.0, 1.0, 1.0, 0.65]);
    }
    b.verts
}

pub fn build_race_delta(
    atlas: &FontAtlas,
    cfg: &crate::config::SkinConfig,
    input: &RaceDeltaInput,
    width: u32,
    height: u32,
) -> Vec<HudVertex> {
    let em = cfg.hud.race_delta;
    if !em.enabled {
        return Vec::new();
    }
    let mut b = HudBuilder::new(atlas);
    let (w, h) = (width as f32, height as f32);
    let refd = w.min(h);
    let (cx, cy) = (em.x * w, em.y * h);
    let a = em.alpha;

    let (text, leader) = race_delta_text(input.delta);
    let side_col = |i: usize| {
        srgb8_to_linear(
            [
                (input.colors[i][0] * 255.0) as u8,
                (input.colors[i][1] * 255.0) as u8,
                (input.colors[i][2] * 255.0) as u8,
            ],
            a,
        )
    };
    let label_col = srgb8_to_linear([138, 138, 146], a);
    let value_col = match leader {
        1 => side_col(0),
        -1 => side_col(1),
        _ => srgb8_to_linear(cfg.interface_text_color, a),
    };

    let label_px = refd * 0.0163 * em.scale;
    let value_px = refd * 0.034 * em.scale;
    let sub_px = refd * 0.0155 * em.scale;

    // Grey uppercase label, exactly like the game's panel captions.
    b.text(
        "SCORE LEAD",
        cx,
        cy - value_px * 0.95,
        label_px,
        Align::Center,
        label_col,
    );
    b.text(&text, cx, cy, value_px, Align::Center, value_col);

    // Accuracy gap as the quiet second line.
    let acc_gap = race_acc_gap(input.main.accuracy_pct, input.ghost.accuracy_pct);
    b.text(
        &format!("{acc_gap:+.2}% ACC"),
        cx,
        cy + sub_px * 1.55,
        sub_px,
        Align::Center,
        label_col,
    );

    // Solid arrow pointing at the leading side (none in a dead heat).
    if leader != 0 {
        let tw = atlas.measure(&text, value_px);
        let ah = value_px * 0.42;
        let ymid = cy - value_px * 0.33;
        let gap = refd * 0.012 * em.scale;
        let (base_x, tip_x) = if leader > 0 {
            let x = cx - tw * 0.5 - gap;
            (x, x - ah * 0.9)
        } else {
            let x = cx + tw * 0.5 + gap;
            (x, x + ah * 0.9)
        };
        for pos in [
            [tip_x, ymid],
            [base_x, ymid - ah * 0.5],
            [base_x, ymid + ah * 0.5],
        ] {
            b.verts.push(HudVertex {
                pos,
                uv: [0.0, 0.0],
                color: value_col,
                mode: 0.0,
                _pad: 0.0,
            });
        }
    }

    // A dead run's number froze: say so on its side of the widget.
    let fail_col = srgb8_to_linear([225, 90, 60], a);
    let fail_dx = refd * 0.085 * em.scale;
    if input.failed[0] {
        b.text("FAILED", cx - fail_dx, cy, sub_px, Align::Right, fail_col);
    }
    if input.failed[1] {
        b.text("FAILED", cx + fail_dx, cy, sub_px, Align::Left, fail_col);
    }

    // Tournament-style lead bar: grows from the centre toward the leader
    // in that side's colour, on the game's health-bar track grey.
    let bar_h = (refd * 0.0112 * em.scale).max(2.5);
    let bar_y = cy + sub_px * 2.4;
    let half_len = refd * 0.22 * em.scale;
    b.rect(
        cx - half_len,
        bar_y,
        half_len * 2.0,
        bar_h,
        srgb8_to_linear([40, 40, 44], 0.6 * a),
    );
    let fill = input.bar.clamp(-1.0, 1.0);
    if fill != 0.0 {
        let len = half_len * fill.abs();
        let col = side_col(usize::from(fill < 0.0));
        let x = if fill > 0.0 { cx - len } else { cx };
        b.rect(x, bar_y, len, bar_h, col);
    }
    // Centre notch so the origin reads even with an empty bar.
    let nw = (refd * 0.0016 * em.scale).max(1.5);
    b.rect(
        cx - nw * 0.5,
        bar_y - bar_h * 0.35,
        nw,
        bar_h * 1.7,
        srgb8_to_linear([225, 225, 230], 0.9 * a),
    );

    b.verts
}

/// Converts a side's cursor colour (0..1 sRGB) to a vertex colour.
fn cursor_col(c: [f32; 3], alpha: f32) -> [f32; 4] {
    srgb8_to_linear(
        [
            (c[0] * 255.0) as u8,
            (c[1] * 255.0) as u8,
            (c[2] * 255.0) as u8,
        ],
        alpha,
    )
}

/// Builds the race delta graph for the ghost results screen: the score gap
/// over the whole map in the free band right of the cover, area-filled in
/// the leading side's colour, with lead-change dots and the peak lead
/// annotated. Tells at a glance where the race was decided.
pub fn build_race_graph(
    atlas: &FontAtlas,
    series: &crate::race::RaceSeries,
    colors: [[f32; 3]; 2],
    names: [&str; 2],
    width: u32,
    height: u32,
    portrait: bool,
) -> Vec<HudVertex> {
    let n = series.samples.len();
    if n < 2 {
        return Vec::new();
    }
    let mut b = HudBuilder::new(atlas);
    let (w, h) = (width as f32, height as f32);
    let fr = w.min(h);

    // The band ends well above the 'played by' lines and the grade
    // letters (tops ≈ 0.363 h): nothing of the graph may reach into the
    // per-side text zone below.
    let (gx0, gx1, gy0, gy1) = if portrait {
        (w * 0.06, w * 0.94, h * 0.215, h * 0.345)
    } else {
        (w * 0.227, w * 0.965, h * 0.19, h * 0.345)
    };

    let label_col = srgb8_to_linear([138, 138, 146], 1.0);

    // One legend line, right-aligned above the band and clear of the
    // header text column: RACE DELTA · <main> vs <ghost>, each name in
    // its side's colour, the key to reading the fills below.
    let segs = [
        ("RACE DELTA".to_string(), label_col),
        ("   ".to_string(), label_col),
        (names[0].to_string(), cursor_col(colors[0], 0.95)),
        ("  vs  ".to_string(), label_col),
        (names[1].to_string(), cursor_col(colors[1], 0.95)),
    ];
    let mut leg_px = fr * 0.0185;
    let width_at = |px: f32| segs.iter().map(|(t, _)| atlas.measure(t, px)).sum::<f32>();
    let max_leg = (gx1 - gx0) * 0.62;
    if width_at(leg_px) > max_leg {
        leg_px *= max_leg / width_at(leg_px);
    }
    let mut lx = gx1 - width_at(leg_px);
    for (t, c) in &segs {
        lx = b.text(t, lx, gy0 - fr * 0.012, leg_px, Align::Left, *c);
    }

    let t0 = series.samples[0].t_ms;
    let span_t = (series.samples[n - 1].t_ms - t0).max(1.0);
    let x_of = |t: f64| gx0 + (((t - t0) / span_t) as f32) * (gx1 - gx0);

    let pos_max = series
        .samples
        .iter()
        .map(|p| p.score_delta.max(0))
        .max()
        .unwrap_or(0);
    let neg_max = series
        .samples
        .iter()
        .map(|p| (-p.score_delta).max(0))
        .max()
        .unwrap_or(0);
    let zy = gy0 + (gy1 - gy0) * crate::race::graph_zero_share(pos_max, neg_max);
    let scale_pos = (zy - gy0) / pos_max.max(1) as f32;
    let scale_neg = (gy1 - zy) / neg_max.max(1) as f32;
    let y_of = |d: i64| {
        if d >= 0 {
            zy - d as f32 * scale_pos
        } else {
            zy + (-d) as f32 * scale_neg
        }
    };

    // Zero line across the band.
    b.line(
        [gx0, zy],
        [gx1, zy],
        (fr * 0.0012).max(1.0),
        srgb8_to_linear([70, 72, 80], 0.9),
    );

    // Area fill between curve and zero line, tinted by whoever leads that
    // segment (raw triangles, because the band is not axis-aligned).
    let fills = [cursor_col(colors[0], 0.20), cursor_col(colors[1], 0.24)];
    let mut tri = |p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], color: [f32; 4]| {
        for pos in [p0, p1, p2] {
            b.verts.push(HudVertex {
                pos,
                uv: [0.0, 0.0],
                color,
                mode: 0.0,
                _pad: 0.0,
            });
        }
    };
    for pair in series.samples.windows(2) {
        let (pa, pb) = (&pair[0], &pair[1]);
        let (xa, xb) = (x_of(pa.t_ms), x_of(pb.t_ms));
        let (ya, yb) = (y_of(pa.score_delta), y_of(pb.score_delta));
        let col = fills[usize::from(pa.score_delta + pb.score_delta < 0)];
        tri([xa, zy], [xa, ya], [xb, yb], col);
        tri([xa, zy], [xb, yb], [xb, zy], col);
    }

    // The delta curve itself.
    let ink = srgb8_to_linear([225, 225, 230], 0.95);
    let thick = (fr * 0.0022).max(1.0);
    let mut prev: Option<[f32; 2]> = None;
    for p in &series.samples {
        let q = [x_of(p.t_ms), y_of(p.score_delta)];
        if let Some(o) = prev {
            b.line(o, q, thick, ink);
        }
        prev = Some(q);
    }

    // Lead changes as dots on the zero line.
    let dot = (fr * 0.004).max(2.5);
    for &t in &series.lead_changes {
        b.rect(
            x_of(t) - dot * 0.5,
            zy - dot * 0.5,
            dot,
            dot,
            [1.0, 1.0, 1.0, 0.95],
        );
    }

    // Peak lead, annotated in the leader's colour and kept inside the band.
    if let Some(peak) = series
        .samples
        .iter()
        .max_by_key(|p| p.score_delta.abs())
        .filter(|p| p.score_delta != 0)
    {
        let (px, py) = (x_of(peak.t_ms), y_of(peak.score_delta));
        let col = cursor_col(colors[usize::from(peak.score_delta < 0)], 1.0);
        b.rect(px - dot * 0.5, py - dot * 0.5, dot, dot, col);
        let (txt, _) = race_delta_text(peak.score_delta);
        let label = format!("{} at {}", txt, clock(peak.t_ms));
        let px_size = fr * 0.019;
        let (tx, align) = if px > gx0 + (gx1 - gx0) * 0.72 {
            (px - fr * 0.008, Align::Right)
        } else {
            (px + fr * 0.008, Align::Left)
        };
        let below = py + px_size + fr * 0.006;
        let ty = if peak.score_delta >= 0 {
            (py - fr * 0.010).max(gy0 + px_size)
        } else if below <= gy1 - fr * 0.002 {
            below
        } else {
            // Valley touches the band's bottom: label above the point,
            // over the fill, clear of the 'played by' line underneath.
            py - fr * 0.010
        };
        // A quiet backdrop keeps the annotation readable where it crosses
        // the curve or a fill.
        let tw = atlas.measure(&label, px_size);
        let bx0 = if align == Align::Right { tx - tw } else { tx };
        b.rect(
            bx0 - fr * 0.005,
            ty - px_size,
            tw + fr * 0.010,
            px_size * 1.4,
            srgb8_to_linear([10, 11, 14], 0.75),
        );
        b.text(&label, tx, ty, px_size, align, col);
    }

    b.verts
}
