//! The hint and flash overlays as state machines, and the float overlay loop.
//!
//! The pane is captured once: its screen and some scrollback. The overlay shows `rows` rows of that
//! capture, from row `top`, and only the matches in those rows get labels. Page Up, Page Down, the
//! arrow keys, Home and End move `top`.

use crate::actions;
use crate::config::Config;
use crate::flash;
use crate::hints;
use crate::input::{self, Key, Modifier, Scroll};
use crate::patterns::{self, Found, Pattern};
use crate::render::{self, Marks, Style};
use crate::rex::{CaptureJob, Size, Target};
use crate::screen::{Line, Screen};
use crossterm::{
    cursor::{Hide, Show},
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::collections::HashMap;
use std::io::{self, BufWriter};

#[derive(Clone, Copy)]
pub enum Mode {
    Hint,
    Flash,
}

#[derive(Default)]
pub struct LaunchOpts {
    pub cols: Option<usize>,
    pub rows: Option<usize>,
    pub capture_file: Option<String>,
    pub capture_live: bool,
    pub no_history: bool,
}

pub struct Picked {
    pub text: String,
    pub is_uri: bool,
    pub modifier: Modifier,
    pub hint: String,
}

pub enum Step {
    Continue,
    Pick(Picked),
    Cancel,
}

pub trait Overlay {
    fn query(&self) -> String {
        String::new()
    }
    /// The rows on display: `rows` rows from row `top` of the screen. Only matches there get labels.
    fn set_view(&mut self, top: usize, rows: usize);
    fn marks(&self) -> Marks;
    fn step(&mut self, key: Key) -> Step;
}

/// The captured screen with its scrollback, and everything found in it.
pub struct Loaded {
    pub screen: Screen,
    pub lines: Vec<Line>,
    pub found: Vec<Found>,
    /// The first row of the live screen. The overlay starts there.
    pub live_top: usize,
}

/// The last `n` lines of `s`, for `n` >= 1. Lines end with '\n'.
#[cfg(test)]
fn tail_lines(s: &str, n: usize) -> &str {
    s.rmatch_indices('\n').nth(n).map_or(s, |(i, _)| &s[i + 1..])
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

impl Loaded {
    /// `cols` and `pane_rows` are the size of the captured pane. Up to `scrollback` rows above its screen are kept.
    #[cfg(test)]
    pub fn new(vt: &str, cols: usize, pane_rows: usize, scrollback: usize, patterns: &[Pattern]) -> Loaded {
        let mut loaded = Self::capture(vt, cols, pane_rows, scrollback);
        loaded.index(0, cols, patterns);
        loaded
    }

    fn capture(vt: &str, cols: usize, pane_rows: usize, scrollback: usize) -> Loaded {
        let keep = pane_rows + scrollback;
        let screen = Screen::parse_recent(vt, cols, keep);
        let live_top = screen.rows.len().saturating_sub(pane_rows);
        Loaded { screen, lines: Vec::new(), found: Vec::new(), live_top }
    }

    fn index(&mut self, first: usize, cols: usize, patterns: &[Pattern]) {
        self.lines = patterns::join_wrapped_matches(patterns, self.screen.lines_from(first), cols);
        self.found = patterns::find_all(patterns, &self.lines);
    }

    /// Whether the character at `index` of line `line` is on display.
    fn in_view(&self, line: usize, index: usize, top: usize, rows: usize) -> bool {
        let row = self.lines[line].pos[index].0;
        row >= top && row < top.saturating_add(rows)
    }
}

/// The new first row of the view after a scroll key. The view never goes past the captured rows.
pub fn scrolled(top: usize, total: usize, rows: usize, scroll: Scroll) -> usize {
    let max = total.saturating_sub(rows);
    let new = match scroll {
        Scroll::LineUp => top.saturating_sub(1),
        Scroll::LineDown => top + 1,
        Scroll::PageUp => top.saturating_sub(rows),
        Scroll::PageDown => top + rows,
        Scroll::Top => 0,
        Scroll::Bottom => max,
    };
    new.min(max)
}

#[cfg(test)]
pub fn overlay<'a>(mode: Mode, loaded: &'a Loaded, cfg: &Config, view: (usize, usize)) -> Box<dyn Overlay + 'a> {
    resume(mode, loaded, cfg, view, String::new())
}

fn resume<'a>(
    mode: Mode,
    loaded: &'a Loaded,
    cfg: &Config,
    view: (usize, usize),
    query: String,
) -> Box<dyn Overlay + 'a> {
    let alphabet = cfg.alphabet_chars();
    match mode {
        Mode::Hint => Box::new(Hint::new(loaded, alphabet, cfg.hint_position == "right", view)),
        Mode::Flash => Box::new(Flash { loaded, alphabet, query, view }),
    }
}

pub fn style(cfg: &Config, dim: bool) -> Style {
    Style::new(&cfg.hint_style, &cfg.highlight_style, dim)
}

struct Hint<'a> {
    loaded: &'a Loaded,
    alphabet: Vec<char>,
    right: bool,
    /// (top, rows) of the view.
    view: (usize, usize),
    /// One text per distinct match text in view, most important first.
    texts: Vec<&'a str>,
    /// The text group of each entry of `loaded.found`. `None` when the match is not in view.
    group_of: Vec<Option<usize>>,
    /// `labels[g]` is the label of text group `g`. Groups past the last label have none.
    labels: Vec<String>,
    typed: String,
}

impl<'a> Hint<'a> {
    fn new(loaded: &'a Loaded, alphabet: Vec<char>, right: bool, view: (usize, usize)) -> Self {
        let mut hint = Hint {
            loaded,
            alphabet,
            right,
            view,
            texts: Vec::new(),
            group_of: Vec::new(),
            labels: Vec::new(),
            typed: String::new(),
        };
        hint.rebuild();
        hint
    }

    /// Same text, same label. The most important texts come first and get the shortest labels.
    fn rebuild(&mut self) {
        let loaded: &'a Loaded = self.loaded;
        let (top, rows) = self.view;
        let found = &loaded.found;
        let mut order: Vec<usize> = (0..found.len())
            .filter(|&i| loaded.in_view(found[i].line, found[i].start, top, rows))
            .collect();
        order.sort_by(|&a, &b| {
            found[b]
                .weight
                .cmp(&found[a].weight)
                .then(found[a].line.cmp(&found[b].line))
                .then(found[a].start.cmp(&found[b].start))
        });
        let mut texts: Vec<&'a str> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        let mut group_of = vec![None; found.len()];
        for &i in &order {
            let text = found[i].text.as_str();
            group_of[i] = Some(*index.entry(text).or_insert_with(|| {
                texts.push(text);
                texts.len() - 1
            }));
        }
        self.labels = hints::assign(texts.len(), &self.alphabet);
        self.texts = texts;
        self.group_of = group_of;
        self.typed.clear();
    }
}

fn is_frame_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '│' | '┃' | '║' | '|' | '>' | '█'..='▏')
}

/// Whether `curr` continues the same wrapped OSC 8 hyperlink from the end of the previous row.
fn is_wrapped_link_continuation(lines: &[Line], prev: &Found, curr: &Found) -> bool {
    if !prev.is_uri || !curr.is_uri || prev.text != curr.text {
        return false;
    }
    let prev_line = &lines[prev.line];
    let curr_line = &lines[curr.line];
    if prev.end == 0 || curr.start >= curr_line.pos.len() {
        return false;
    }
    let prev_end_row = prev_line.pos[prev.end - 1].0;
    let curr_start_row = curr_line.pos[curr.start].0;
    if prev_end_row + 1 != curr_start_row {
        return false;
    }
    let prev_tail_byte = prev_line.byte.get(prev.end).copied().unwrap_or(prev_line.text.len());
    let curr_head_byte = curr_line.byte[curr.start];
    prev_line.text[prev_tail_byte..].chars().all(is_frame_char)
        && curr_line.text[..curr_head_byte].chars().all(is_frame_char)
}

impl Overlay for Hint<'_> {
    fn set_view(&mut self, top: usize, rows: usize) {
        if self.view != (top, rows) {
            self.view = (top, rows);
            self.rebuild();
        }
    }

    fn marks(&self) -> Marks {
        let mut marks = Marks::default();
        let typed_len = self.typed.chars().count();
        let visible: Vec<(usize, &str)> = self.loaded.found.iter().enumerate()
            .filter_map(|(i, _)| {
                let label = self.group_of[i].and_then(|g| self.labels.get(g))?.as_str();
                label.starts_with(&self.typed).then_some((i, label))
            })
            .collect();
        let mut idx = 0;
        while idx < visible.len() {
            let (_, label) = visible[idx];
            let mut end = idx + 1;
            while end < visible.len()
                && is_wrapped_link_continuation(
                    &self.loaded.lines,
                    &self.loaded.found[visible[end - 1].0],
                    &self.loaded.found[visible[end].0],
                )
            {
                end += 1;
            }
            let mut cells = Vec::new();
            for &(i, _) in &visible[idx..end] {
                let f = &self.loaded.found[i];
                let slice = &self.loaded.lines[f.line].pos[f.start..f.end];
                for &cell in slice {
                    marks.highlight.insert(cell);
                }
                cells.extend_from_slice(slice);
            }
            let rest: Vec<char> = label.chars().skip(typed_len).collect();
            if rest.len() <= cells.len() {
                let start = if self.right { cells.len() - rest.len() } else { 0 };
                for (k, ch) in rest.into_iter().enumerate() {
                    marks.labels.insert(cells[start + k], ch);
                }
            }
            idx = end;
        }
        marks
    }

    fn step(&mut self, key: Key) -> Step {
        match key {
            Key::Cancel => Step::Cancel,
            Key::Backspace => {
                self.typed.pop();
                Step::Continue
            }
            Key::Enter | Key::Redraw | Key::Scroll(_) => Step::Continue,
            Key::Char(c, modifier) => {
                let c = lower(c);
                if !self.alphabet.contains(&c) {
                    return if c == 'q' { Step::Cancel } else { Step::Continue };
                }
                let mut next = self.typed.clone();
                next.push(c);
                if let Some(g) = self.labels.iter().position(|l| *l == next) {
                    let is_uri = self.loaded.found.iter().any(|f| f.is_uri && f.text == self.texts[g]);
                    return Step::Pick(Picked { text: self.texts[g].to_string(), is_uri, modifier, hint: next });
                }
                // A prefix that matches no label starts over.
                self.typed = if self.labels.iter().any(|l| l.starts_with(&next)) { next } else { String::new() };
                Step::Continue
            }
        }
    }
}

struct Flash<'a> {
    loaded: &'a Loaded,
    alphabet: Vec<char>,
    query: String,
    /// (top, rows) of the view.
    view: (usize, usize),
}

impl Flash<'_> {
    /// The matches of the query that are in view, and their labels.
    fn hits(&self) -> (Vec<flash::Hit>, Vec<Option<char>>) {
        let (top, rows) = self.view;
        let mut hits = flash::search(&self.loaded.lines, &self.query);
        hits.retain(|h| self.loaded.in_view(h.line, h.start, top, rows));
        flash::sort_bottom_first(&mut hits, &self.loaded.lines);
        let labels = flash::labels(&hits, &self.loaded.lines, &self.alphabet);
        (hits, labels)
    }
}

/// Where a flash label goes: over the character after the match, else over the last character of it.
fn flash_label_cell(line: &Line, h: &flash::Hit) -> (usize, usize) {
    let last = line.pos[h.end - 1];
    match line.pos.get(h.end) {
        Some(&next) if next.0 == last.0 => next,
        _ => last,
    }
}

impl Overlay for Flash<'_> {
    fn query(&self) -> String {
        self.query.clone()
    }

    fn set_view(&mut self, top: usize, rows: usize) {
        self.view = (top, rows);
    }

    fn marks(&self) -> Marks {
        let (hits, labels) = self.hits();
        let mut marks = Marks::default();
        for (h, label) in hits.iter().zip(&labels) {
            let line = &self.loaded.lines[h.line];
            for &cell in &line.pos[h.start..h.end] {
                marks.highlight.insert(cell);
            }
            if let Some(ch) = label {
                marks.labels.insert(flash_label_cell(line, h), *ch);
            }
        }
        marks
    }

    fn step(&mut self, key: Key) -> Step {
        let (hits, labels) = self.hits();
        let pick = |i: usize, modifier: Modifier| {
            let hint = labels[i].map(String::from).unwrap_or_default();
            let (text, is_uri) = flash::pick_text(&self.loaded.lines, &self.loaded.found, &hits[i]);
            Step::Pick(Picked { text, is_uri, modifier, hint })
        };
        match key {
            Key::Cancel => Step::Cancel,
            Key::Backspace => {
                self.query.pop();
                Step::Continue
            }
            Key::Enter if hits.len() == 1 => pick(0, Modifier::Main),
            Key::Enter | Key::Redraw | Key::Scroll(_) => Step::Continue,
            Key::Char(c, modifier) => {
                if let Some(i) = labels.iter().position(|l| *l == Some(lower(c))) {
                    return pick(i, modifier);
                }
                if modifier == Modifier::Main || modifier == Modifier::Shift {
                    self.query.push(c);
                }
                Step::Continue
            }
        }
    }
}

/// Raw mode and the alternate screen, undone when it is dropped.
struct Guard;

impl Guard {
    fn enter() -> io::Result<Guard> {
        terminal::enable_raw_mode()?;
        Ok(Guard)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

fn io_err(e: io::Error) -> String {
    format!("terminal: {e}")
}

/// Runs the action of a pick: copy first, then paste, open or the configured command.
pub fn perform(cfg: &Config, picked: &Picked, target: &Target, cwd: Option<&str>) -> Result<Option<Target>, String> {
    actions::perform(cfg, &picked.text, picked.is_uri, picked.modifier, &picked.hint, target, cwd)
}

fn read_and_remove_capture_file(path: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok();
    let _ = std::fs::remove_file(path);
    content
}

/// Maps a scroll position from a live-only capture to the corresponding row once scrollback is prepended.
fn remap_top_for_history(old_top: usize, old_total: usize, full_total: usize) -> usize {
    full_total.saturating_sub(old_total.saturating_sub(old_top))
}

enum LoopOutcome {
    Done(Option<Picked>),
    Upgrade { query: String, top: usize, scroll: Scroll },
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    out: &mut BufWriter<io::Stdout>,
    mode: Mode,
    loaded: &mut Loaded,
    pane_cols: usize,
    patterns: &[Pattern],
    cfg: &Config,
    style: &Style,
    mut top: usize,
    mut initial_query: String,
    spawn_history: Option<&Target>,
    history_job: &mut Option<CaptureJob>,
) -> Result<LoopOutcome, String> {
    let total = loaded.screen.rows.len();
    let (mut cols, mut rows) = terminal::size().map_err(io_err)?;
    let mut first = total;
    let mut active: Option<Box<dyn Overlay>> = None;
    let mut history_started = history_job.is_some();
    let mut first_frame = true;
    loop {
        if !first_frame {
            // The size is read for every subsequent frame. Rex resizes a new float a moment after it starts.
            (cols, rows) = terminal::size().map_err(io_err)?;
        }
        first_frame = false;
        let (cols_u, rows_u) = (cols as usize, rows as usize);
        top = top.min(total.saturating_sub(rows_u));
        // An empty flash query has no marks. Flush the first frame before indexing.
        let plain = active.is_none() && matches!(mode, Mode::Flash) && initial_query.is_empty();
        if plain {
            render::draw(out, &loaded.screen, &Marks::default(), style, cols_u, top, rows_u).map_err(io_err)?;
            if !history_started {
                history_started = true;
                if let Some(target) = spawn_history {
                    *history_job = Some(target.spawn_capture_vt());
                }
            }
        }
        if active.is_none() || top < first {
            // Index visible rows (plus wrapped context) initially, and expand once on first scroll into history.
            first = if active.is_none() { loaded.screen.context_start(top, pane_cols) } else { 0 };
            let query = active.map(|o| o.query()).unwrap_or_else(|| std::mem::take(&mut initial_query));
            loaded.index(first, pane_cols, patterns);
            active = Some(resume(mode, loaded, cfg, (top, rows_u), query));
        }
        let overlay = active.as_mut().unwrap();
        overlay.set_view(top, rows_u);
        if !plain {
            render::draw(out, &loaded.screen, &overlay.marks(), style, cols_u, top, rows_u).map_err(io_err)?;
            if !history_started {
                history_started = true;
                if let Some(target) = spawn_history {
                    *history_job = Some(target.spawn_capture_vt());
                }
            }
        }
        match input::read().map_err(io_err)? {
            Key::Redraw => {
                queue!(out, Clear(ClearType::All)).map_err(io_err)?;
            }
            Key::Scroll(s) if history_job.is_some() => {
                return Ok(LoopOutcome::Upgrade {
                    query: overlay.query(),
                    top,
                    scroll: s,
                });
            }
            Key::Scroll(s) => top = scrolled(top, total, rows_u, s),
            key => match overlay.step(key) {
                Step::Continue => {}
                Step::Pick(p) => return Ok(LoopOutcome::Done(Some(p))),
                Step::Cancel => return Ok(LoopOutcome::Done(None)),
            },
        }
    }
}

/// The float overlay: this process owns a terminal that covers the pane.
pub fn run(
    mode: Mode,
    target: &Target,
    cfg: &Config,
    cwd: Option<&str>,
    launch: &LaunchOpts,
) -> Result<Option<Target>, String> {
    let prefetched_vt = launch.capture_file.as_deref().and_then(read_and_remove_capture_file);
    let prefetched_size = match (launch.cols, launch.rows) {
        (Some(columns), Some(rows)) => Some(Size { columns, rows }),
        _ => None,
    };
    let is_live_only = prefetched_vt.is_some() && launch.capture_live;

    let (patterns, size, vt) = match (prefetched_size, prefetched_vt) {
        (Some(size), Some(vt)) => {
            let patterns = patterns::build(cfg.patterns.as_deref(), &cfg.extra)?;
            (patterns, size, vt)
        }
        (opt_size, opt_vt) => std::thread::scope(|scope| {
            let capture = opt_vt.is_none().then(|| scope.spawn(|| target.capture_vt()));
            let size_job = opt_size.is_none().then(|| scope.spawn(|| target.size()));
            let patterns = patterns::build(cfg.patterns.as_deref(), &cfg.extra)?;
            let size = match (opt_size, size_job) {
                (Some(s), _) => s,
                (None, Some(j)) => j.join().map_err(|_| "size task panicked".to_string())??,
                _ => unreachable!(),
            };
            let vt = match (opt_vt, capture) {
                (Some(v), _) => v,
                (None, Some(j)) => j.join().map_err(|_| "capture task panicked".to_string())??,
                _ => unreachable!(),
            };
            Ok::<_, String>((patterns, size, vt))
        })?,
    };

    let initial_scrollback = if is_live_only { 0 } else { cfg.scrollback };
    let mut loaded = Loaded::capture(&vt, size.columns, size.rows, initial_scrollback);
    drop(vt);
    let style = style(cfg, cfg.dim);
    let wants_history = is_live_only && cfg.scrollback > 0 && !launch.no_history;

    let picked = {
        let _guard = Guard::enter().map_err(io_err)?;
        let mut out = BufWriter::with_capacity(65536, io::stdout());
        queue!(out, EnterAlternateScreen, Hide, Clear(ClearType::All)).map_err(io_err)?;
        let mut history_job: Option<CaptureJob> = None;
        let spawn_history = wants_history.then_some(target);
        let live_top = loaded.live_top;
        match run_loop(
            &mut out,
            mode,
            &mut loaded,
            size.columns,
            &patterns,
            cfg,
            &style,
            live_top,
            String::new(),
            spawn_history,
            &mut history_job,
        )? {
            LoopOutcome::Done(p) => p,
            LoopOutcome::Upgrade { query, top, scroll } => {
                let mut full_loaded = history_job
                    .take()
                    .and_then(|job| job.wait().ok())
                    .map(|full_vt| Loaded::capture(&full_vt, size.columns, size.rows, cfg.scrollback));
                let old_total = loaded.screen.rows.len();
                let upgraded = full_loaded.is_some();
                let active_loaded = full_loaded.as_mut().unwrap_or(&mut loaded);
                let full_total = active_loaded.screen.rows.len();
                let (_, rows) = terminal::size().map_err(io_err)?;
                let base_top = if upgraded {
                    remap_top_for_history(top, old_total, full_total)
                } else {
                    top
                };
                let next_top = scrolled(base_top, full_total, rows as usize, scroll);
                match run_loop(
                    &mut out,
                    mode,
                    active_loaded,
                    size.columns,
                    &patterns,
                    cfg,
                    &style,
                    next_top,
                    query,
                    None,
                    &mut None,
                )? {
                    LoopOutcome::Done(p) => p,
                    LoopOutcome::Upgrade { .. } => unreachable!(),
                }
            }
        }
    };

    match picked {
        Some(p) => perform(cfg, &p, target, cwd),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(vt: &str) -> Loaded {
        Loaded::new(vt, 80, 3, 0, &patterns::build(None, &[]).unwrap())
    }

    fn cfg(json: &str) -> Config {
        Config::from_json(json).unwrap()
    }

    fn pick(step: Step) -> (String, Modifier, String) {
        match step {
            Step::Pick(p) => (p.text, p.modifier, p.hint),
            _ => panic!("expected a pick"),
        }
    }

    #[test]
    fn tail_lines_keeps_whole_lines() {
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc\n");
    }

    #[test]
    fn tail_lines_of_short_text_is_all_of_it() {
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb\n");
    }

    #[test]
    fn hint_label_picks_the_match() {
        let l = loaded("see https://example.com/a ok\n\n\n");
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        assert_eq!(
            pick(o.step(Key::Char('a', Modifier::Main))),
            ("https://example.com/a".into(), Modifier::Main, "a".into())
        );
    }

    #[test]
    fn codex_wrapped_url_is_one_target_in_hint_and_flash() {
        let vt = concat!(
            "  https://example.com/rexflash/wrapped-url/first-segment/second-segment/third-segment/fourth-segment/fifth-segment/sixth-segment\r\n",
            "  /seventh-segment/eighth-segment?view=details&lang=ja\n",
        );
        let expected = "https://example.com/rexflash/wrapped-url/first-segment/second-segment/third-segment/fourth-segment/fifth-segment/sixth-segment/seventh-segment/eighth-segment?view=details&lang=ja";
        let l = Loaded::new(vt, 128, 2, 0, &patterns::build(None, &[]).unwrap());
        assert_eq!(l.found.len(), 1);
        assert_eq!(l.found[0].text, expected);
        assert_eq!((l.screen.rows.len(), l.live_top), (2, 0));
        let boundary = l.lines[0].char_index(l.lines[0].text.find("/seventh").unwrap());
        assert_eq!(l.lines[0].pos[boundary], (1, 2));

        for modifier in [Modifier::Main, Modifier::Ctrl, Modifier::Shift, Modifier::Alt] {
            let mut hint = overlay(Mode::Hint, &l, &cfg("{}"), (0, 2));
            assert_eq!(hint.marks().labels.len(), 1);
            assert!(hint.marks().highlight.contains(&(1, 2)));
            assert!(!hint.marks().highlight.contains(&(1, 1)));
            assert_eq!(pick(hint.step(Key::Char('a', modifier))).0, expected);
        }
        for query in ["seventh", "sixth-segment/seventh"] {
            let mut flash = overlay(Mode::Flash, &l, &cfg("{}"), (0, 2));
            for ch in query.chars() {
                assert!(matches!(flash.step(Key::Char(ch, Modifier::Main)), Step::Continue));
            }
            assert_eq!(pick(flash.step(Key::Enter)).0, expected);
        }
    }

    #[test]
    fn codex_hyphen_wrapped_path_is_one_target_in_hint_and_flash() {
        let vt = concat!(
            "  変更範囲と検証項目は採用に向けた追加調査・設計案 (\x1b[7;32m/private/tmp/gemini-api-audit-\x1b[0m\r\n",
            "  \x1b[7;32m20261125/adoption-plan.md\x1b[0m)にまとめました。\n",
        );
        let expected = "/private/tmp/gemini-api-audit-20261125/adoption-plan.md";
        let l = Loaded::new(vt, 87, 2, 0, &patterns::build(None, &[]).unwrap());
        assert_eq!(l.screen.rows[0].len(), 82);
        assert_eq!(l.screen.rows.len(), 2);
        assert_eq!(l.found.len(), 1);
        assert_eq!(l.found[0].text, expected);
        let line = &l.lines[l.found[0].line];
        let boundary = line.char_index(line.text.find("20261125").unwrap());
        assert_eq!(line.pos[boundary], (1, 2));

        for modifier in [Modifier::Main, Modifier::Ctrl, Modifier::Shift, Modifier::Alt] {
            let mut hint = overlay(Mode::Hint, &l, &cfg("{}"), (0, 2));
            assert_eq!(hint.marks().labels.len(), 1);
            assert!(hint.marks().highlight.contains(&(1, 2)));
            assert!(!hint.marks().highlight.contains(&(1, 1)));
            assert_eq!(pick(hint.step(Key::Char('a', modifier))).0, expected);
        }
        for query in ["20261125", "audit-20261125"] {
            let mut flash = overlay(Mode::Flash, &l, &cfg("{}"), (0, 2));
            for ch in query.chars() {
                assert!(matches!(flash.step(Key::Char(ch, Modifier::Main)), Step::Continue));
            }
            assert_eq!(pick(flash.step(Key::Enter)).0, expected);
        }
    }

    #[test]
    fn hint_uppercase_label_is_a_shift_pick() {
        let l = loaded("see https://example.com/a ok\n\n\n");
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        assert_eq!(pick(o.step(Key::Char('A', Modifier::Shift))).1, Modifier::Shift);
    }

    // Alphabet "abc" and 6 matches give the labels a, ba, bb, bc, ca, cb.
    const SIX_PATHS: &str = "a/b1 c/d2 e/f3 g/h4 i/j5 k/l6\n\n\n";

    #[test]
    fn hint_two_letter_label_needs_both_keys() {
        let l = loaded(SIX_PATHS);
        let mut o = overlay(Mode::Hint, &l, &cfg(r#"{"alphabet":"abc"}"#), (0, usize::MAX));
        assert!(matches!(o.step(Key::Char('b', Modifier::Main)), Step::Continue));
        assert_eq!(pick(o.step(Key::Char('a', Modifier::Main))), ("c/d2".into(), Modifier::Main, "ba".into()));
    }

    #[test]
    fn hint_q_and_escape_cancel() {
        let l = loaded("x\n\n\n");
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        assert!(matches!(o.step(Key::Char('q', Modifier::Main)), Step::Cancel));
        assert!(matches!(o.step(Key::Cancel), Step::Cancel));
    }

    #[test]
    fn hint_hides_labels_that_do_not_start_with_the_typed_prefix() {
        let l = loaded(SIX_PATHS);
        let mut o = overlay(Mode::Hint, &l, &cfg(r#"{"alphabet":"abc"}"#), (0, usize::MAX));
        let before = o.marks().labels.len();
        o.step(Key::Char('b', Modifier::Main));
        // Before: 1 cell for "a" and 2 cells for each of the 5 other labels. After "b": the last letter of ba, bb, bc.
        assert_eq!((before, o.marks().labels.len()), (11, 3));
    }

    #[test]
    fn flash_query_then_label_picks_the_whole_match() {
        let l = loaded("open https://example.com/a now\n\n\n");
        let mut o = overlay(Mode::Flash, &l, &cfg("{}"), (0, usize::MAX));
        for c in "exa".chars() {
            assert!(matches!(o.step(Key::Char(c, Modifier::Main)), Step::Continue));
        }
        assert_eq!(
            pick(o.step(Key::Char('a', Modifier::Main))),
            ("https://example.com/a".into(), Modifier::Main, "a".into())
        );
    }

    #[test]
    fn flash_label_never_equals_the_next_character() {
        // "exa" is followed by 'm', so typing 'm' extends the query instead of picking.
        let l = loaded("open https://example.com/a now\n\n\n");
        let mut o = overlay(Mode::Flash, &l, &cfg("{}"), (0, usize::MAX));
        for c in "exa".chars() {
            o.step(Key::Char(c, Modifier::Main));
        }
        assert!(matches!(o.step(Key::Char('m', Modifier::Main)), Step::Continue));
        assert_eq!(o.marks().highlight.len(), 4);
    }

    #[test]
    fn flash_enter_picks_only_a_single_hit() {
        let l = loaded("one two\n\n\n");
        let mut o = overlay(Mode::Flash, &l, &cfg("{}"), (0, usize::MAX));
        o.step(Key::Char('o', Modifier::Main));
        assert!(matches!(o.step(Key::Enter), Step::Continue));
        o.step(Key::Char('n', Modifier::Main));
        assert_eq!(pick(o.step(Key::Enter)).0, "one");
    }

    // Five rows, one path each. A pane of 2 rows leaves 3 rows of scrollback.
    const FIVE_ROWS: &str = "p/a1\np/b2\np/c3\np/d4\np/e5\n";

    fn with_scrollback() -> Loaded {
        Loaded::new(FIVE_ROWS, 80, 2, 10, &patterns::build(None, &[]).unwrap())
    }

    #[test]
    fn the_live_screen_is_the_last_pane_rows() {
        assert_eq!(with_scrollback().live_top, 3);
    }

    #[test]
    fn scrollback_is_limited_to_the_configured_rows() {
        let l = Loaded::new(FIVE_ROWS, 80, 2, 1, &patterns::build(None, &[]).unwrap());
        assert_eq!((l.screen.rows.len(), l.live_top), (3, 1));
    }

    #[test]
    fn hint_labels_only_the_matches_in_view() {
        let l = with_scrollback();
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        o.set_view(3, 2);
        let rows: std::collections::BTreeSet<usize> = o.marks().labels.keys().map(|c| c.0).collect();
        assert_eq!(rows, [3, 4].into());
        o.set_view(0, 2);
        let rows: std::collections::BTreeSet<usize> = o.marks().labels.keys().map(|c| c.0).collect();
        assert_eq!(rows, [0, 1].into());
    }

    #[test]
    fn initial_hint_view_excludes_history_and_labels_restart_when_scrolled() {
        let l = with_scrollback();
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (3, 2));
        assert!(o.marks().labels.keys().all(|&(row, _)| row >= 3));
        // "p/d4" is the first match in view, so it has the first label.
        assert_eq!(pick(o.step(Key::Char('a', Modifier::Main))).0, "p/d4");
        o.set_view(0, 2);
        assert_eq!(pick(o.step(Key::Char('a', Modifier::Main))).0, "p/a1");
    }

    #[test]
    fn flash_finds_only_the_matches_in_view() {
        let l = with_scrollback();
        let mut o = overlay(Mode::Flash, &l, &cfg("{}"), (0, usize::MAX));
        o.set_view(3, 2);
        o.step(Key::Char('p', Modifier::Main));
        assert_eq!(o.marks().highlight.len(), 2);
        o.set_view(0, 5);
        assert_eq!(o.marks().highlight.len(), 5);
    }

    #[test]
    fn scrolling_moves_the_view_and_stops_at_the_ends() {
        // 10 captured rows, 4 rows on display: top can be 0..=6.
        assert_eq!(scrolled(3, 10, 4, Scroll::LineUp), 2);
        assert_eq!(scrolled(3, 10, 4, Scroll::LineDown), 4);
        assert_eq!(scrolled(3, 10, 4, Scroll::PageUp), 0);
        assert_eq!(scrolled(3, 10, 4, Scroll::PageDown), 6);
        assert_eq!(scrolled(3, 10, 4, Scroll::Top), 0);
        assert_eq!(scrolled(3, 10, 4, Scroll::Bottom), 6);
        assert_eq!(scrolled(0, 10, 4, Scroll::LineUp), 0);
        assert_eq!(scrolled(6, 10, 4, Scroll::LineDown), 6);
    }

    #[test]
    fn scrolling_a_short_capture_stays_at_the_top() {
        assert_eq!(scrolled(0, 3, 10, Scroll::PageDown), 0);
    }

    #[test]
    fn hint_picks_the_osc8_destination_with_each_modifier() {
        let l = loaded("see \x1b]8;;https://example.com/hidden\x07仕様書\x1b]8;;\x07\n\n\n");
        for (key, modifier) in [('a', Modifier::Main), ('A', Modifier::Shift), ('a', Modifier::Ctrl), ('a', Modifier::Alt)] {
            let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
            let Step::Pick(p) = o.step(Key::Char(key, modifier)) else { panic!("expected a pick") };
            assert_eq!(p.text, "https://example.com/hidden");
            assert_eq!(p.modifier, modifier);
            assert!(p.is_uri);
        }
    }

    #[test]
    fn hint_distinguishes_identical_link_text_with_different_destinations() {
        let l = loaded("\x1b]8;;https://one\x07docs\x1b]8;;\x07 \x1b]8;;https://two\x07docs\x1b]8;;\x07\n\n\n");
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        assert_eq!(pick(o.step(Key::Char('a', Modifier::Main))).0, "https://one");
        assert_eq!(pick(o.step(Key::Char('s', Modifier::Main))).0, "https://two");
    }

    #[test]
    fn hint_reuses_the_same_label_for_repeated_destinations() {
        let l = loaded("\x1b]8;;https://same\x07one\x1b]8;;\x07 \x1b]8;;https://same\x07two\x1b]8;;\x07\n\n\n");
        let o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        assert_eq!(o.marks().labels.len(), 2);
        assert!(o.marks().labels.values().all(|&c| c == 'a'));
    }

    #[test]
    fn hint_places_one_label_on_wrapped_osc8_hyperlink_and_highlights_all_rows() {
        // Re-emitted OSC 8 per wrapped line (inside a TUI box) and single OSC 8 spanning CRLF.
        for (vt, left_pos, right_pos, highlight_cell) in [
            (
                "│ See \x1b]8;;https://example.com/a\x07https://example.com/\x1b]8;;\x07 │\r\n\
                 │ \x1b]8;;https://example.com/a\x07continued/path\x1b]8;;\x07 ok   │\n",
                (0, 6),
                (1, 15),
                (1, 2),
            ),
            (
                "  \x1b]8;;https://example.com/b\x07first-row\r\n  second-row\x1b]8;;\x07\n",
                (0, 2),
                (1, 11),
                (1, 2),
            ),
        ] {
            let l = Loaded::new(vt, 80, 3, 0, &patterns::build(None, &[]).unwrap());
            let left = overlay(Mode::Hint, &l, &cfg("{}"), (0, 3));
            let marks = left.marks();
            assert_eq!(marks.labels.len(), 1, "{vt:?}");
            assert_eq!(marks.labels.get(&left_pos), Some(&'a'), "{vt:?}");
            assert!(marks.highlight.contains(&highlight_cell), "{vt:?}");

            let right = overlay(Mode::Hint, &l, &cfg(r#"{"hint_position":"right"}"#), (0, 3));
            let rmarks = right.marks();
            assert_eq!(rmarks.labels.len(), 1, "{vt:?}");
            assert_eq!(rmarks.labels.get(&right_pos), Some(&'a'), "{vt:?}");
        }
    }

    #[test]
    fn hint_keeps_label_when_wrapped_osc8_first_row_scrolls_off_and_on_distinct_list_items() {
        let wrapped = "\x1b]8;;https://example.com/a\x07row0\r\nrow1\x1b]8;;\x07\n";
        let l = Loaded::new(wrapped, 80, 2, 0, &patterns::build(None, &[]).unwrap());
        let scrolled = overlay(Mode::Hint, &l, &cfg("{}"), (1, 1));
        assert_eq!(scrolled.marks().labels.get(&(1, 0)), Some(&'a'));

        let list = "- \x1b]8;;https://example.com/a\x07item1\x1b]8;;\x07\r\n- \x1b]8;;https://example.com/a\x07item2\x1b]8;;\x07\n";
        let l2 = Loaded::new(list, 80, 2, 0, &patterns::build(None, &[]).unwrap());
        let o2 = overlay(Mode::Hint, &l2, &cfg("{}"), (0, 2));
        assert_eq!(o2.marks().labels.len(), 2);
        assert_eq!(o2.marks().labels.get(&(0, 2)), Some(&'a'));
        assert_eq!(o2.marks().labels.get(&(1, 2)), Some(&'a'));
    }

    #[test]
    fn flash_searches_visible_osc8_text_and_picks_its_destination() {
        let l = loaded("see \x1b]8;;https://example.com/hidden\x07仕様書\x1b]8;;\x07\n\n\n");
        assert!(flash::search(&l.lines, "hidden").is_empty());
        let mut o = overlay(Mode::Flash, &l, &cfg("{}"), (0, usize::MAX));
        for c in "仕様".chars() {
            assert!(matches!(o.step(Key::Char(c, Modifier::Main)), Step::Continue));
        }
        let Step::Pick(p) = o.step(Key::Enter) else { panic!("expected a pick") };
        assert_eq!(p.text, "https://example.com/hidden");
        assert!(p.is_uri);
    }

    #[test]
    fn osc8_state_survives_discarded_history() {
        let vt = "\x1b]8;;https://example.com/history\x07zero\none\ntwo\nthree\nfour\nfive\x1b]8;;\x07\n";
        let l = Loaded::new(vt, 80, 2, 1, &patterns::build(None, &[]).unwrap());
        assert_eq!((l.screen.rows.len(), l.live_top, l.found.len()), (3, 1, 3));
        assert!(l.found.iter().all(|f| f.is_uri && f.text == "https://example.com/history"));
        let mut o = overlay(Mode::Hint, &l, &cfg("{}"), (0, usize::MAX));
        o.set_view(l.live_top, 2);
        assert_eq!(pick(o.step(Key::Char('a', Modifier::Main))).0, "https://example.com/history");
    }

    #[test]
    fn lazy_index_keeps_absolute_positions_and_flash_query_on_scroll() {
        let pats = patterns::build(None, &[]).unwrap();
        let mut l = Loaded::capture(FIVE_ROWS, 80, 2, 10);
        let first = l.screen.context_start(l.live_top, 80);
        l.index(first, 80, &pats);
        assert_eq!(l.lines.len(), 2);
        let config = cfg("{}");
        let mut flash = overlay(Mode::Flash, &l, &config, (3, 2));
        flash.step(Key::Char('p', Modifier::Main));
        assert!(flash.marks().highlight.contains(&(3, 0)));
        let query = flash.query();
        drop(flash);
        l.index(0, 80, &pats);
        let flash = resume(Mode::Flash, &l, &config, (0, 2), query);
        assert!(flash.marks().highlight.contains(&(0, 0)));
        assert_eq!(flash.marks().highlight.len(), 2);
    }

    #[test]
    fn live_index_includes_wrapped_context_and_inherited_links() {
        let pats = patterns::build(None, &[]).unwrap();
        for (vt, expected) in [
            ("history\n  /src/long-\n  filename.rs", "/src/long-filename.rs"),
            ("history\nhttps://example.com/longer", "https://example.com/longer"),
            ("\x1b]8;;https://hidden\x07history\nolder\nvisible", "https://hidden"),
        ] {
            let mut l = Loaded::capture(vt, 16, 1, 1);
            l.index(l.screen.context_start(l.live_top, 16), 16, &pats);
            assert_eq!(l.found.last().unwrap().text, expected);
        }
    }

    #[test]
    fn remap_top_for_history_aligns_live_view_when_scrollback_loads() {
        assert_eq!(remap_top_for_history(0, 76, 2076), 2000);
        assert_eq!(remap_top_for_history(2, 76, 2076), 2002);
        assert_eq!(remap_top_for_history(0, 76, 76), 0);
    }

    #[test]
    fn read_and_remove_capture_file_unlinks_after_reading() {
        let path = std::env::temp_dir().join(format!("rexflash-cap-test-{}", std::process::id()));
        std::fs::write(&path, "hello\r\n").unwrap();
        assert_eq!(read_and_remove_capture_file(path.to_str().unwrap()).as_deref(), Some("hello\r\n"));
        assert!(!path.exists());
        assert_eq!(read_and_remove_capture_file(path.to_str().unwrap()), None);
    }
}
