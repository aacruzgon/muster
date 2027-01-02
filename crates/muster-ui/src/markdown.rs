//! Markdown, as agents write it in tasks, notes and reports, set as cells.
//!
//! The text is untrusted: any agent writes it. It becomes text styles and nothing
//! else. A link is its text and its address, and nothing opens it; an image is its alt
//! text, and nothing fetches it; HTML is shown as it was written; and every span is
//! written through the [`Canvas`], which drops control characters. Before that, what a
//! terminal would act on and what wouldn't be seen (a change of direction, a zero-width
//! character) is written out, `\u{202e}`, so it is shown, not obeyed and not missed.
//!
//! In the vivid [`Style`] headings take the key ink, links and bare addresses the link
//! ink, inline code the code ink, and code that names a file, or a path in the text,
//! the path ink; in the quiet style they are gray, as before. Text is measured by
//! display width ([`width`]), so wide characters wrap and line up.

use std::borrow::Cow;

use muster_core::readable;
use pulldown_cmark::{Alignment, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui_core::layout::Rect;

use unicode_segmentation::UnicodeSegmentation as _;

use crate::canvas::{Canvas, Pen, grapheme_width, take_width, width};
use crate::theme::{Ink, Style};

/// What is read beyond `CommonMark`: tables, strike-through and task lists, the parts
/// of GitHub's Markdown that agents write.
fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// How many bytes of quote and list markers (`>`, `-`, `*`, `+`, `1.`, `1)` and the
/// spaces between them) a line may begin with; the rest of such a run is dropped
/// before parsing. pulldown-cmark's work on each line grows with the containers open
/// at it, so a 4 MiB note (the server's cap on a write) of a million `>` and a million
/// lines after them would take minutes to hours; capped, no line opens more than 64
/// containers.
const MAX_LEAD: usize = 64;

/// How much of a text is read for its first sentence or its one-line form: a strip
/// or a card shows a few lines of it, and they are drawn every frame.
const HEAD_BYTES: usize = 16 * 1024;

/// The ink and panel of code, inline or in a block: dimmed, on a subtle panel. In the
/// vivid style inline code takes [`Ink::Code`], or [`Ink::Path`] when it names a file.
const CODE_INK: Ink = Ink::Fg2;
const CODE_BG: Ink = Ink::Panel;

/// The extensions that make a word a file's name: what agents name in reports.
const EXTENSIONS: [&str; 40] = [
    "rs", "md", "toml", "json", "jsonl", "yaml", "yml", "py", "sh", "ts", "tsx", "js", "mjs",
    "txt", "png", "svg", "lock", "html", "css", "sql", "surql", "go", "c", "h", "cpp", "swift",
    "kt", "java", "rb", "cfg", "ini", "conf", "log", "xml", "csv", "service", "plist", "pdf",
    "bundle", "patch",
];

/// Whether `word`, inline code or a word of text, names a file or a directory: no
/// spaces, only the characters paths use, and a `/` between names or a known
/// extension (`src/theme.rs`, `docs/ui/`, `Cargo.toml`, `src/x.rs:42`). In text, where
/// `and/or` is a word, a `/` alone isn't enough: it needs an extension or a leading
/// `./`, `../`, `~/` or `/`.
pub fn is_path(word: &str, in_text: bool) -> bool {
    // A `:line` or `:line:col` after the name.
    let name = word.trim_end_matches(|c: char| c.is_ascii_digit() || c == ':');
    let name = if name.len() < word.len() && word[name.len()..].starts_with(':') {
        name
    } else {
        word
    };
    if name.is_empty()
        || name.contains("//")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./~@+".contains(c))
        || !name.chars().any(|c| c.is_ascii_alphabetic())
    {
        return false;
    }
    let file = name.rsplit('/').next().unwrap_or(name);
    let ext = file
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && EXTENSIONS.contains(&ext));
    let rooted = ["./", "../", "~/", "/"].iter().any(|p| name.starts_with(p)) && name.len() > 2;
    if in_text {
        ext || rooted
    } else {
        ext || rooted || (name.contains('/') && !name.starts_with('@'))
    }
}

/// Whether `word` is a web address.
fn is_url(word: &str) -> bool {
    (word.starts_with("https://") || word.starts_with("http://")) && word.len() > 8
}

/// One line of set text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    /// Its runs of text, each in its pen.
    pub spans: Vec<(String, Pen)>,
    /// A panel under the line from this column to the end of its room: a code
    /// block's lines.
    pub fill: Option<(u16, Ink)>,
}

impl Line {
    /// A line of one run.
    pub fn text(text: impl Into<String>, pen: Pen) -> Self {
        Self {
            spans: vec![(text.into(), pen)],
            fill: None,
        }
    }

    /// An empty line.
    pub fn blank() -> Self {
        Self::default()
    }

    /// The line with `indent` spaces before it.
    #[must_use]
    pub fn indented(mut self, indent: u16) -> Self {
        if indent > 0 {
            self.spans
                .insert(0, (" ".repeat(usize::from(indent)), Pen::new(Ink::Fg)));
            self.fill = self.fill.map(|(from, ink)| (from + indent, ink));
        }
        self
    }

    /// Its text without styles.
    pub fn plain(&self) -> String {
        self.spans.iter().map(|(t, _)| t.as_str()).collect()
    }

    /// Draws the line at `(x, y)` in at most `room` cells; a run that doesn't fit
    /// ends in `…`.
    pub fn draw(&self, c: &mut Canvas, x: u16, y: u16, room: u16) {
        if let Some((from, ink)) = self.fill {
            c.panel(Rect::new(x + from, y, room.saturating_sub(from), 1), ink);
        }
        let end = x.saturating_add(room);
        let mut at = x;
        for (text, pen) in &self.spans {
            if at >= end {
                break;
            }
            at = c.text_in(at, y, text, end - at, *pen);
        }
    }
}

/// `text` set as lines of at most `room` cells, in `style`.
pub fn render(text: &str, room: u16, style: Style) -> Vec<Line> {
    let mut w = Writer::new(room, style);
    for event in Parser::new_ext(&shallow(text), options()) {
        w.event(seen(event));
    }
    w.finish()
}

/// `event` with the text in it [`readable`]. It is done to what the parser gives, not to what it
/// reads, since an entity (`&#x202e;`) is a character only then.
fn seen(event: Event<'_>) -> Event<'_> {
    match event {
        Event::Text(t) => Event::Text(seen_text(t)),
        Event::Code(t) => Event::Code(seen_text(t)),
        Event::Html(t) => Event::Html(seen_text(t)),
        Event::InlineHtml(t) => Event::InlineHtml(seen_text(t)),
        Event::FootnoteReference(t) => Event::FootnoteReference(seen_text(t)),
        Event::InlineMath(t) => Event::InlineMath(seen_text(t)),
        Event::DisplayMath(t) => Event::DisplayMath(seen_text(t)),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: seen_text(dest_url),
            title,
            id,
        }),
        other => other,
    }
}

fn seen_text(text: CowStr<'_>) -> CowStr<'_> {
    let changed = match readable(&text) {
        Cow::Borrowed(_) => None,
        Cow::Owned(out) => Some(out),
    };
    changed.map_or(text, CowStr::from)
}

/// `text` with each line's run of quote and list markers cut to [`MAX_LEAD`] bytes. A
/// line ends at LF or at CR, as `CommonMark` reads them.
fn shallow(text: &str) -> Cow<'_, str> {
    let lead = |line: &str| {
        line.bytes()
            .take_while(|b| b" \t>-*+.)0123456789".contains(b))
            .count()
    };
    if !text.split(['\n', '\r']).any(|line| lead(line) > MAX_LEAD) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        // The run is ASCII, so its byte counts are char boundaries.
        let n = lead(rest);
        if n > MAX_LEAD {
            out.push_str(&rest[..MAX_LEAD]);
            rest = &rest[n..];
        }
        if let Some(end) = rest.find(['\n', '\r']) {
            out.push_str(&rest[..=end]);
            rest = &rest[end + 1..];
        } else {
            out.push_str(rest);
            return Cow::Owned(out);
        }
    }
}

/// The first [`HEAD_BYTES`] of `text`, cut at a character's edge.
fn head(text: &str) -> &str {
    let mut end = text.len().min(HEAD_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What contains the text being set, outermost first.
#[derive(Debug)]
enum Container {
    /// A block quote: a bar before each line.
    Quote,
    /// A list, and the number of its next item when it is ordered.
    List(Option<u64>),
    /// A list item: its marker on its first line, its width of spaces after.
    Item { marker: String, shown: bool },
}

/// Runs of text, each in its pen.
type Runs = Vec<(String, Pen)>;

/// A table being read.
#[derive(Debug, Default)]
struct Table {
    aligns: Vec<Alignment>,
    /// Each row, and whether it is the head.
    rows: Vec<(bool, Vec<Runs>)>,
    row: Vec<Runs>,
    head: bool,
}

/// Turns pulldown-cmark's events into [`Line`]s.
struct Writer {
    room: u16,
    style: Style,
    out: Vec<Line>,
    /// The inline runs of the block being read.
    runs: Vec<(String, Pen)>,
    containers: Vec<Container>,
    /// How many of `containers` are quotes.
    quotes: usize,
    strong: u32,
    emphasis: u32,
    strike: u32,
    heading: Option<HeadingLevel>,
    /// Each open link's address, and where its text starts in `runs`.
    links: Vec<(String, usize)>,
    /// How deep in images, and the alt text so far.
    image: u32,
    alt: String,
    code: Option<String>,
    html: Option<String>,
    table: Option<Table>,
    /// Whether the next block is set apart by a blank line.
    gap: bool,
}

impl Writer {
    fn new(room: u16, style: Style) -> Self {
        Self {
            room: room.max(1),
            style,
            out: Vec::new(),
            runs: Vec::new(),
            containers: Vec::new(),
            quotes: 0,
            strong: 0,
            emphasis: 0,
            strike: 0,
            heading: None,
            links: Vec::new(),
            image: 0,
            alt: String::new(),
            code: None,
            html: None,
            table: None,
            gap: false,
        }
    }

    /// The pen for text here.
    fn pen(&self) -> Pen {
        let vivid = self.style == Style::Vivid;
        let mut pen = Pen::new(if self.quotes > 0 { Ink::Fg2 } else { Ink::Fg });
        let head = if vivid { Ink::Key } else { Ink::Fg };
        match self.heading {
            Some(HeadingLevel::H1) => pen = Pen::bold(head).underlined(),
            Some(HeadingLevel::H2) => pen = Pen::bold(head),
            Some(_) if vivid => pen = Pen::bold(Ink::Key),
            Some(_) => pen = pen.strong(),
            None => {}
        }
        if vivid && !self.links.is_empty() {
            pen = pen.in_ink(Ink::Link);
        }
        if self.strong > 0 {
            pen = pen.strong();
        }
        if self.emphasis > 0 {
            pen = pen.italic();
        }
        if self.strike > 0 {
            pen = pen.in_ink(Ink::Fg3).crossed();
        }
        if !self.links.is_empty() {
            pen = pen.underlined();
        }
        pen
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => {
                if self.image > 0 {
                    self.alt.push_str(&code);
                } else {
                    let ink = match self.style {
                        Style::Quiet => CODE_INK,
                        Style::Vivid if is_path(code.trim(), false) => Ink::Path,
                        Style::Vivid => Ink::Code,
                    };
                    self.runs
                        .push((code.into_string(), Pen::new(ink).on(CODE_BG)));
                }
            }
            // HTML is shown as written: as text, never interpreted.
            Event::Html(html) | Event::InlineHtml(html) => match &mut self.html {
                Some(block) => block.push_str(&html),
                None => self.text(&html),
            },
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.runs.push(("\n".to_owned(), self.pen())),
            Event::Rule => {
                self.open_block();
                let room = self.room.saturating_sub(self.prefix_width());
                let mut spans = self.prefix();
                spans.push(("─".repeat(usize::from(room)), Pen::new(Ink::Line)));
                self.out.push(Line { spans, fill: None });
                self.gap = true;
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                self.runs.push((mark.to_owned(), Pen::new(Ink::Fg2)));
            }
            // Footnotes and maths aren't turned on; their text is kept if they come.
            Event::FootnoteReference(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.text(&text);
            }
        }
    }

    fn text(&mut self, text: &str) {
        if self.image > 0 {
            self.alt.push_str(text);
        } else if let Some(code) = &mut self.code {
            code.push_str(text);
        } else if let Some(html) = &mut self.html {
            html.push_str(text);
        } else if self.style == Style::Vivid && self.links.is_empty() && self.strike == 0 {
            self.marked_text(text);
        } else {
            let pen = self.pen();
            self.runs.push((text.to_owned(), pen));
        }
    }

    /// Text in the vivid style: a bare address in the link ink and a path in the path
    /// ink, the rest in the pen here. Punctuation around a word stays in the pen.
    fn marked_text(&mut self, text: &str) {
        let pen = self.pen();
        let mut plain = String::new();
        for piece in text.split_inclusive(char::is_whitespace) {
            let word = piece.trim_end_matches(char::is_whitespace);
            let space = &piece[word.len()..];
            let core = word
                .trim_start_matches(['(', '[', '"', '\'', '<'])
                .trim_end_matches(['.', ',', ';', ':', ')', ']', '"', '\'', '>', '!', '?']);
            let ink = if is_url(core) {
                Some(Ink::Link)
            } else if is_path(core, true) {
                Some(Ink::Path)
            } else {
                None
            };
            let Some(ink) = ink.filter(|_| !core.is_empty()) else {
                plain.push_str(piece);
                continue;
            };
            let at = word.find(core).unwrap_or(0);
            plain.push_str(&word[..at]);
            if !plain.is_empty() {
                self.runs.push((std::mem::take(&mut plain), pen));
            }
            self.runs.push((core.to_owned(), pen.in_ink(ink)));
            plain.push_str(&word[at + core.len()..]);
            plain.push_str(space);
        }
        if !plain.is_empty() {
            self.runs.push((plain, pen));
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.open_block(),
            Tag::Heading { level, .. } => {
                self.open_block();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.open_block();
                self.push(Container::Quote);
            }
            Tag::CodeBlock(_) => {
                self.open_block();
                self.code = Some(String::new());
            }
            Tag::HtmlBlock => {
                self.open_block();
                self.html = Some(String::new());
            }
            Tag::List(first) => {
                self.open_block();
                self.push(Container::List(first));
            }
            Tag::Item => {
                self.flush();
                self.gap = false;
                let marker = self.next_marker();
                self.push(Container::Item {
                    marker,
                    shown: false,
                });
            }
            Tag::Table(aligns) => {
                self.open_block();
                self.table = Some(Table {
                    aligns,
                    ..Table::default()
                });
            }
            Tag::TableHead => {
                if let Some(t) = &mut self.table {
                    t.head = true;
                }
            }
            Tag::Emphasis => self.emphasis += 1,
            Tag::Strong => self.strong += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                self.links.push((dest_url.into_string(), self.runs.len()));
            }
            Tag::Image { .. } => self.image += 1,
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.close_block(),
            // A heading sits on what it heads, with no blank line between.
            TagEnd::Heading(_) => {
                self.flush();
                self.heading = None;
                self.gap = false;
            }
            TagEnd::BlockQuote(_) | TagEnd::List(_) => {
                self.flush();
                self.pop();
                self.gap = true;
            }
            TagEnd::CodeBlock => self.code_block(),
            TagEnd::HtmlBlock => {
                let html = self.html.take().unwrap_or_default();
                for line in html.lines() {
                    self.runs.push((line.to_owned(), Pen::new(Ink::Fg2)));
                    self.flush();
                }
                self.gap = true;
            }
            TagEnd::Item => {
                self.flush();
                // An empty item still shows its marker.
                if let Some(Container::Item { shown: false, .. }) = self.containers.last() {
                    let spans = self.prefix();
                    self.out.push(Line { spans, fill: None });
                }
                self.pop();
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.runs);
                if let Some(t) = &mut self.table {
                    t.row.push(cell);
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.row);
                    t.rows.push((t.head, row));
                    t.head = false;
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.set_table(&t);
                }
                self.gap = true;
            }
            TagEnd::Emphasis => self.emphasis = self.emphasis.saturating_sub(1),
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => self.end_link(),
            TagEnd::Image => {
                self.image = self.image.saturating_sub(1);
                if self.image == 0 {
                    // Only the alt text: the image is never fetched.
                    let alt = std::mem::take(&mut self.alt);
                    let alt = alt.trim();
                    let text = if alt.is_empty() {
                        "[image]".to_owned()
                    } else {
                        format!("[image: {alt}]")
                    };
                    self.runs.push((text, Pen::new(Ink::Fg3)));
                }
            }
            _ => {}
        }
    }

    /// A link is its text, then its address when that says something more; nothing
    /// opens it.
    fn end_link(&mut self) {
        let Some((url, from)) = self.links.pop() else {
            return;
        };
        let shown: String = self.runs[from.min(self.runs.len())..]
            .iter()
            .map(|(t, _)| t.as_str())
            .collect();
        let bare = url.strip_prefix("mailto:").unwrap_or(&url);
        if !url.is_empty() && shown.trim() != bare {
            let ink = match self.style {
                Style::Vivid => Ink::Link,
                Style::Quiet => Ink::Fg3,
            };
            self.runs.push((format!(" ({url})"), Pen::new(ink)));
        }
    }

    /// Opens a container.
    fn push(&mut self, c: Container) {
        if matches!(c, Container::Quote) {
            self.quotes += 1;
        }
        self.containers.push(c);
    }

    /// Closes the innermost container.
    fn pop(&mut self) {
        if let Some(Container::Quote) = self.containers.pop() {
            self.quotes -= 1;
        }
    }

    /// The marker of a new item in the innermost list.
    fn next_marker(&mut self) -> String {
        let depth = self
            .containers
            .iter()
            .filter(|c| matches!(c, Container::List(_)))
            .count();
        let list = self.containers.iter_mut().rev().find_map(|c| match c {
            Container::List(next) => Some(next),
            _ => None,
        });
        if let Some(Some(n)) = list {
            let marker = format!("{n}. ");
            *n = n.saturating_add(1);
            marker
        } else {
            let bullets = ["• ", "– ", "· "];
            bullets[depth.saturating_sub(1) % bullets.len()].to_owned()
        }
    }

    /// A new block begins: what was read before it is set, and a blank line parts them.
    fn open_block(&mut self) {
        self.flush();
        if self.gap && !self.out.is_empty() {
            let spans = self.bars();
            self.out.push(Line { spans, fill: None });
        }
        self.gap = false;
    }

    fn close_block(&mut self) {
        self.flush();
        self.gap = true;
    }

    /// The quote bars alone, for a blank line inside a quote.
    fn bars(&self) -> Vec<(String, Pen)> {
        self.containers
            .iter()
            .filter(|c| matches!(c, Container::Quote))
            .map(|_| ("│ ".to_owned(), Pen::new(Ink::Line2)))
            .collect()
    }

    /// The width of a line's prefix: quote bars and list indents.
    fn prefix_width(&self) -> u16 {
        let w: usize = self
            .containers
            .iter()
            .map(|c| match c {
                Container::Quote => 2,
                Container::List(_) => 0,
                Container::Item { marker, .. } => width(marker),
            })
            .sum();
        u16::try_from(w).unwrap_or(u16::MAX).min(self.room / 2)
    }

    /// The next line's prefix: a bar per quote, and per item its marker on its first
    /// line and as many spaces after, so its text hangs. A prefix wider than half the
    /// room loses its outermost parts.
    fn prefix(&mut self) -> Vec<(String, Pen)> {
        let half = usize::from(self.room / 2);
        let mut spans = Vec::new();
        let mut used = 0;
        let mut full = false;
        // Innermost first, so the parts that don't fit are the outermost; every
        // item's marker counts as shown, whether it fits or not.
        for c in self.containers.iter_mut().rev() {
            let w = match c {
                Container::Quote => 2,
                Container::List(_) => continue,
                Container::Item { marker, .. } => width(marker),
            };
            full = full || used + w > half;
            let first = match c {
                Container::Item { shown, .. } => !std::mem::replace(shown, true),
                _ => false,
            };
            if full {
                continue;
            }
            used += w;
            spans.push(match c {
                Container::Quote => ("│ ".to_owned(), Pen::new(Ink::Line2)),
                Container::Item { marker, .. } if first => (marker.clone(), Pen::new(Ink::Fg2)),
                _ => (" ".repeat(w), Pen::new(Ink::Fg)),
            });
        }
        spans.reverse();
        spans
    }

    /// Sets the inline runs read so far, wrapped after the prefix.
    fn flush(&mut self) {
        if self.runs.iter().all(|(t, _)| t.trim().is_empty()) {
            self.runs.clear();
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        let room = self.room.saturating_sub(self.prefix_width()).max(1);
        for line in wrap(&runs, room) {
            let mut spans = self.prefix();
            spans.extend(line);
            self.out.push(Line { spans, fill: None });
        }
    }

    /// A code block: its lines as written, tabs as spaces, cut where they pass the
    /// room, on a panel.
    fn code_block(&mut self) {
        let code = self.code.take().unwrap_or_default();
        let room = self.room.saturating_sub(self.prefix_width());
        let text_room = usize::from(room.saturating_sub(2).max(1));
        for line in code.trim_end_matches('\n').split('\n') {
            let line = line.replace('\t', "    ");
            let mut rest = line.trim_end_matches('\r');
            let mut pieces: Vec<&str> = Vec::new();
            while !rest.is_empty() {
                let mut piece = take_width(rest, text_room);
                if piece.is_empty() {
                    // A grapheme wider than the room goes on a line of its own.
                    piece = rest.graphemes(true).next().unwrap_or(rest);
                }
                pieces.push(piece);
                rest = &rest[piece.len()..];
            }
            if pieces.is_empty() {
                pieces.push("");
            }
            for piece in pieces {
                let mut spans = self.prefix();
                let from = u16::try_from(spans.iter().map(|(t, _)| width(t)).sum::<usize>())
                    .unwrap_or(u16::MAX);
                spans.push((format!(" {piece}"), Pen::new(CODE_INK)));
                self.out.push(Line {
                    spans,
                    fill: Some((from, CODE_BG)),
                });
            }
        }
        self.gap = true;
    }

    /// A table: columns as wide as their widest cell, the head bold over a rule. When
    /// the columns don't fit, the widest give way, each cell cut with `…`; when they
    /// still don't, each row is set as `head: value` lines.
    fn set_table(&mut self, t: &Table) {
        let cols = t.rows.iter().map(|(_, r)| r.len()).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let room = usize::from(self.room.saturating_sub(self.prefix_width()));
        let mut widths = vec![0_usize; cols];
        for (_, row) in &t.rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(runs_width(cell));
            }
        }
        let total = |w: &[usize]| w.iter().sum::<usize>() + 2 * (w.len() - 1);
        while total(&widths) > room {
            let (i, widest) = widths
                .iter()
                .copied()
                .enumerate()
                .max_by_key(|(_, w)| *w)
                .unwrap_or((0, 0));
            if widest <= 4 {
                break;
            }
            widths[i] -= 1;
        }
        if total(&widths) > room {
            self.table_as_records(t);
            return;
        }
        for (head, row) in &t.rows {
            let mut spans = self.prefix();
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    spans.push(("  ".to_owned(), Pen::new(Ink::Fg)));
                }
                let cell = row.get(i).map_or(&[][..], Vec::as_slice);
                let mut cell = clip(cell, *w);
                if *head {
                    for (_, pen) in &mut cell {
                        *pen = pen.strong();
                    }
                }
                let pad = w.saturating_sub(runs_width(&cell));
                let (before, after) = match t.aligns.get(i) {
                    Some(Alignment::Right) => (pad, 0),
                    Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                spans.push((" ".repeat(before), Pen::new(Ink::Fg)));
                spans.extend(cell);
                spans.push((" ".repeat(after), Pen::new(Ink::Fg)));
            }
            self.out.push(Line { spans, fill: None });
            if *head {
                let mut spans = self.prefix();
                spans.push(("─".repeat(total(&widths)), Pen::new(Ink::Line)));
                self.out.push(Line { spans, fill: None });
            }
        }
    }

    /// A table too wide for its room: each row as `head: value` lines.
    fn table_as_records(&mut self, t: &Table) {
        let head: Vec<String> = t
            .rows
            .iter()
            .find(|(h, _)| *h)
            .map(|(_, r)| r.iter().map(|c| runs_text(c).trim().to_owned()).collect())
            .unwrap_or_default();
        let mut first = true;
        for (_, row) in t.rows.iter().filter(|(h, _)| !*h) {
            if !first {
                let spans = self.bars();
                self.out.push(Line { spans, fill: None });
            }
            first = false;
            for (i, cell) in row.iter().enumerate() {
                let name = head.get(i).cloned().unwrap_or_default();
                if !name.is_empty() {
                    let ink = match self.style {
                        Style::Vivid => Ink::Key,
                        Style::Quiet => Ink::Fg2,
                    };
                    self.runs.push((format!("{name}: "), Pen::bold(ink)));
                }
                self.runs.extend(cell.iter().cloned());
                self.flush();
            }
        }
    }
}

impl Writer {
    fn finish(mut self) -> Vec<Line> {
        self.flush();
        self.out
    }
}

/// The width of runs in cells.
fn runs_width(runs: &[(String, Pen)]) -> usize {
    runs.iter().map(|(t, _)| width(t)).sum()
}

fn runs_text(runs: &[(String, Pen)]) -> String {
    runs.iter().map(|(t, _)| t.as_str()).collect()
}

/// `runs` cut to `room` cells, ending in `…` when they were longer, on one line.
fn clip(runs: &[(String, Pen)], room: usize) -> Vec<(String, Pen)> {
    let flat: Vec<(String, Pen)> = runs
        .iter()
        .map(|(t, p)| (t.replace('\n', " "), *p))
        .collect();
    if runs_width(&flat) <= room {
        return flat;
    }
    let mut out = Vec::new();
    let mut left = room.saturating_sub(1);
    let mut last = Pen::new(Ink::Fg);
    for (text, pen) in flat {
        last = pen;
        if left == 0 {
            break;
        }
        let part = take_width(&text, left);
        left -= width(part);
        out.push((part.to_owned(), pen));
        if part.len() < text.len() {
            break;
        }
    }
    if room > 0 {
        out.push(("…".to_owned(), last));
    }
    out
}

/// A word: its pieces in their pens, since one word may change style midway.
type Word = Vec<(String, Pen)>;

/// Wraps styled runs into lines of at most `room` cells, breaking at spaces, at a
/// hard break (`\n`), and inside a word longer than a line. Runs of spaces become one.
/// A grapheme is never split, and a wide one counts as two cells.
pub fn wrap(runs: &[(String, Pen)], room: u16) -> Vec<Vec<(String, Pen)>> {
    let room = usize::from(room.max(1));
    // Words, each with the pen of the space before it, and hard breaks as `None`.
    let mut words: Vec<Option<(Option<Pen>, Word)>> = Vec::new();
    let mut word: Word = Vec::new();
    let mut space: Option<Pen> = None;
    let end_word = |word: &mut Word, space: &mut Option<Pen>, words: &mut Vec<_>| {
        if !word.is_empty() {
            words.push(Some((space.take(), std::mem::take(word))));
        }
    };
    for (text, pen) in runs {
        for g in text.graphemes(true) {
            if g.contains('\n') {
                end_word(&mut word, &mut space, &mut words);
                space = None;
                words.push(None);
            } else if g.chars().all(char::is_whitespace) {
                end_word(&mut word, &mut space, &mut words);
                space.get_or_insert(*pen);
            } else {
                match word.last_mut() {
                    Some((piece, p)) if p == pen => piece.push_str(g),
                    _ => word.push((g.to_owned(), *pen)),
                }
            }
        }
    }
    end_word(&mut word, &mut space, &mut words);

    let mut lines: Vec<Vec<(String, Pen)>> = Vec::new();
    let mut line: Vec<(String, Pen)> = Vec::new();
    let mut used = 0;
    let push = |line: &mut Vec<(String, Pen)>, text: &str, pen: Pen| match line.last_mut() {
        Some((t, p)) if *p == pen => t.push_str(text),
        _ => line.push((text.to_owned(), pen)),
    };
    for item in words {
        let Some((space, word)) = item else {
            lines.push(std::mem::take(&mut line));
            used = 0;
            continue;
        };
        let w = runs_width(&word);
        if used > 0 && used + 1 + w > room {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            push(&mut line, " ", space.unwrap_or(Pen::new(Ink::Fg)));
            used += 1;
        }
        for (piece, pen) in word {
            for g in piece.graphemes(true) {
                let gw = grapheme_width(g);
                if used + gw > room && used > 0 {
                    lines.push(std::mem::take(&mut line));
                    used = 0;
                }
                push(&mut line, g, pen);
                used += gw;
            }
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The text of each block with the Markdown markers removed, and whether it is a
/// heading: a paragraph, a heading, a list item, a code block or a table row.
fn blocks(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut heading = false;
    let mut done = |cur: &mut String, heading: &mut bool| {
        let text = cur.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            out.push((*heading, text));
        }
        cur.clear();
        *heading = false;
    };
    for event in Parser::new_ext(&shallow(head(text)), options()) {
        match seen(event) {
            Event::Text(t)
            | Event::Code(t)
            | Event::Html(t)
            | Event::InlineHtml(t)
            | Event::FootnoteReference(t)
            | Event::InlineMath(t)
            | Event::DisplayMath(t) => cur.push_str(&t),
            Event::SoftBreak | Event::HardBreak | Event::End(TagEnd::TableCell) => cur.push(' '),
            Event::Start(Tag::Heading { .. }) => {
                done(&mut cur, &mut heading);
                heading = true;
            }
            Event::Start(Tag::Item | Tag::TableRow | Tag::TableHead) => {
                done(&mut cur, &mut heading);
            }
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::CodeBlock
                | TagEnd::HtmlBlock
                | TagEnd::TableRow
                | TagEnd::TableHead,
            ) => done(&mut cur, &mut heading),
            _ => {}
        }
    }
    done(&mut cur, &mut heading);
    out
}

/// `text` with its Markdown markers removed, on one line: its first block that isn't
/// a heading (the heading when there is nothing else), from its first 16 KiB.
pub fn plain(text: &str) -> String {
    let blocks = blocks(text);
    blocks
        .iter()
        .find(|(heading, _)| !heading)
        .or_else(|| blocks.first())
        .map(|(_, t)| t.clone())
        .unwrap_or_default()
}

/// The first 16 KiB of `text` with its Markdown markers removed, its blocks on
/// one line.
pub fn flat(text: &str) -> String {
    blocks(text)
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first sentence of `text`'s first block, markers removed: what a strip shows of
/// an agent's note.
pub fn first_sentence(text: &str) -> String {
    let text = plain(text);
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for (i, &(at, ch)) in chars.iter().enumerate() {
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        let Some(&(_, after)) = chars.get(i + 1) else {
            break;
        };
        if !after.is_whitespace() {
            continue;
        }
        // The next word starts a sentence only if it isn't lower case, and "e.g."
        // and its kind end none.
        let next = chars[i + 1..]
            .iter()
            .map(|(_, c)| *c)
            .find(|c| !c.is_whitespace());
        if next.is_some_and(char::is_lowercase) {
            continue;
        }
        let word: String = text[..at]
            .rsplit(char::is_whitespace)
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if ["e.g", "i.e", "vs", "cf", "etc", "approx", "no"].contains(&word.as_str()) {
            continue;
        }
        return text[..at + ch.len_utf8()].to_owned();
    }
    text
}

/// Wraps plain `text` into at most `most` lines of `room` cells, the last ending in
/// `…` when some of it is left.
pub fn wrap_plain(text: &str, room: u16, most: usize) -> Vec<String> {
    let runs = [(text.to_owned(), Pen::new(Ink::Fg))];
    let mut lines: Vec<String> = wrap(&runs, room).iter().map(|l| runs_text(l)).collect();
    if lines.len() > most {
        lines.truncate(most);
        if let Some(last) = lines.last_mut() {
            let keep = usize::from(room).saturating_sub(1);
            let mut cut = take_width(last, keep).to_owned();
            cut.push('…');
            *last = cut;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::plain).collect()
    }

    fn pen_of(lines: &[Line], word: &str) -> Pen {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|(t, _)| t.contains(word))
            .map_or_else(|| panic!("{word} isn't set"), |(_, p)| *p)
    }

    #[test]
    fn emphasis_strong_and_code_are_styles_not_markers() {
        let lines = render("a **bold** and *slanted* and `code` word", 80, Style::Quiet);
        assert_eq!(text(&lines), ["a bold and slanted and code word"]);
        assert_eq!(pen_of(&lines, "bold"), Pen::bold(Ink::Fg));
        assert_eq!(pen_of(&lines, "slanted"), Pen::new(Ink::Fg).italic());
        assert_eq!(pen_of(&lines, "code"), Pen::new(CODE_INK).on(CODE_BG));
    }

    /// What isn't seen, or would act, is written out wherever Markdown has text, whether it was
    /// written as itself or as an entity, and an emoji stays whole.
    #[test]
    fn hidden_characters_are_written_out_in_every_construct() {
        let md = "a\u{202e}b &#x202e;c &#27;[2J\n\n`d\u{200b}` <i\u{2066}> \
                  [e\u{feff}](https://a.io/\u{200f}f)\n\n```\ng\u{9b}1m\n```\n\n\
                  | h\u{2067} |\n|---|\n| ![i\u{2060}](x) |\n\n\u{26a0}\u{fe0f} done";
        let set = text(&render(md, 200, Style::Vivid)).join("\n");
        for want in [
            "a\\u{202e}b \\u{202e}c \\u{1b}[2J",
            "d\\u{200b}",
            "<i\\u{2066}>",
            "e\\u{feff}",
            "https://a.io/\\u{200f}f",
            "g\\u{9b}1m",
            "h\\u{2067}",
            "i\\u{2060}",
            "\u{26a0}\u{fe0f} done",
        ] {
            assert!(set.contains(want), "{want} in {set}");
        }
        let hostile = "x &#x202e;y\u{200b}. More.";
        let want = "x \\u{202e}y\\u{200b}.";
        assert_eq!(first_sentence(hostile), want);
        assert_eq!(plain(hostile), format!("{want} More."));
        assert_eq!(flat(hostile), format!("{want} More."));
    }

    #[test]
    fn list_items_hang_under_their_marker() {
        let md = "- one two three four five six\n- seven\n  1. inner item\n  2. next";
        let lines = render(md, 16, Style::Quiet);
        assert_eq!(
            text(&lines),
            [
                "• one two three",
                "  four five six",
                "• seven",
                "  1. inner item",
                "  2. next",
            ]
        );
    }

    #[test]
    fn paragraphs_and_headings_are_parted_by_a_blank_line() {
        let lines = render("# Title\n\nFirst para.\n\n## Next\nmore", 40, Style::Quiet);
        assert_eq!(text(&lines), ["Title", "First para.", "", "Next", "more"]);
        assert_eq!(pen_of(&lines, "Title"), Pen::bold(Ink::Fg).underlined());
        assert_eq!(pen_of(&lines, "Next"), Pen::bold(Ink::Fg));
    }

    #[test]
    fn a_code_block_keeps_its_lines_on_a_panel() {
        let lines = render("```rust\nfn main() {\n\tx\n}\n```", 30, Style::Quiet);
        assert_eq!(text(&lines), [" fn main() {", "     x", " }"]);
        assert!(lines.iter().all(|l| l.fill == Some((0, CODE_BG))));
    }

    #[test]
    fn a_quote_has_a_bar_and_quieter_ink() {
        let lines = render("> quoted words here\n>\n> more", 40, Style::Quiet);
        assert_eq!(text(&lines), ["│ quoted words here", "│ ", "│ more"]);
        assert_eq!(pen_of(&lines, "quoted").ink(), Ink::Fg2);
    }

    #[test]
    fn a_table_lines_up_and_gives_way_when_narrow() {
        let md = "| name | state |\n|---|--:|\n| alpha | ok |\n| b | failing |";
        let wide = render(md, 40, Style::Quiet);
        assert_eq!(
            text(&wide),
            [
                "name     state",
                "──────────────",
                "alpha       ok",
                "b      failing"
            ]
        );
        assert!(pen_of(&wide, "name").is_bold());
        let narrow = render(md, 6, Style::Quiet);
        assert_eq!(
            text(&narrow),
            [
                "name: ", "alpha", "state:", "ok", "", "name: ", "b", "state:", "failin", "g"
            ]
            .map(str::trim_end)
        );
    }

    #[test]
    fn a_link_shows_its_address_and_an_image_only_its_alt_text() {
        let lines = render(
            "see [the docs](https://example.com/x) and <https://a.io> ![a chart](https://evil.example/pixel.png)",
            200,
            Style::Quiet,
        );
        assert_eq!(
            text(&lines),
            ["see the docs (https://example.com/x) and https://a.io [image: a chart]"]
        );
        assert_eq!(
            pen_of(&lines, "the docs").underlined(),
            pen_of(&lines, "the docs")
        );
        assert!(!lines.iter().any(|l| l.plain().contains("evil.example")));
    }

    #[test]
    fn html_is_shown_as_written() {
        let lines = render(
            "<script>alert(1)</script>\n\ntext <b>bold?</b>",
            80,
            Style::Quiet,
        );
        assert_eq!(
            text(&lines),
            ["<script>alert(1)</script>", "", "text <b>bold?</b>"]
        );
    }

    #[test]
    fn a_long_word_is_cut_to_the_room() {
        let lines = render("abcdefghij klm", 4, Style::Quiet);
        assert_eq!(text(&lines), ["abcd", "efgh", "ij", "klm"]);
    }

    /// Runs `set`, the setting of hostile notes, and fails if it is not done in five
    /// minutes. What the tests hold is that the work grows with the text, not with its
    /// square or with its depth times its lines: at 4 MiB that growth takes hours, so
    /// the bound only has to end a hang, and is far above what a loaded machine takes
    /// (GitHub #481: 11 s at a load of 8, 51 s at 40).
    fn set_without_hanging(set: impl FnOnce() + Send + 'static) {
        let (done, finished) = mpsc::channel();
        let setting = std::thread::spawn(move || {
            set();
            let _ = done.send(());
        });
        assert_ne!(
            finished.recv_timeout(Duration::from_mins(5)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "still setting after five minutes"
        );
        // Done, or a failed assertion in `set`, which `join` hands on.
        if let Err(failed) = setting.join() {
            std::panic::resume_unwind(failed);
        }
    }

    /// A hostile note may be 4 MiB (the server's cap on a write) of nesting and lines
    /// after it: it is set, and its first sentence found, in about the time its text
    /// takes, not its depth times its lines, so it can't freeze the pane that draws it
    /// every frame.
    #[test]
    fn a_note_nested_a_million_deep_is_set_at_once() {
        let deep = ">".repeat(1_000_000);
        let cases = [
            format!("{deep} x{}", "\na".repeat(100_000)),
            format!("{deep} x{}", "\ra".repeat(100_000)),
            format!("{}x{}", "> - ".repeat(250_000), "\na".repeat(100_000)),
            (0..1500).fold(String::new(), |mut list, i| {
                list.push_str(&"  ".repeat(i));
                list.push_str("- l");
                list.push_str(&i.to_string());
                list.push('\n');
                list
            }),
        ];
        set_without_hanging(move || {
            for md in &cases {
                for room in [20, 480] {
                    let lines = render(md, room, Style::Quiet);
                    assert!(lines.iter().all(|l| width(&l.plain()) <= usize::from(room)));
                    assert!(
                        lines
                            .iter()
                            .any(|l| l.plain().contains('x') || l.plain().contains("l0"))
                    );
                }
                // The first 16 KiB may be markers alone, so the sentence may be empty.
                let _ = (first_sentence(md), flat(md));
            }
        });
    }

    /// The vivid style looks for addresses and paths in every word of text and every
    /// code span: 4 MiB notes (the server's cap) made to be all slashes, all
    /// addresses, one long path, one long code span or a word of trailing `:1`s are
    /// set in about the time their text takes, as the quiet style sets them.
    #[test]
    fn hostile_paths_and_addresses_are_set_at_once() {
        const MIB4: usize = 4 * 1024 * 1024;
        let cases = [
            "a/".repeat(MIB4 / 2),
            "https://a.io/ ".repeat(MIB4 / 14),
            format!("`{}`", "a/".repeat(MIB4 / 2 - 1)),
            format!("({}x.rs", "(".repeat(MIB4 - 8)),
            format!("x.rs{}", ":1".repeat(MIB4 / 2 - 4)),
        ];
        set_without_hanging(move || {
            for md in &cases {
                let lines = render(md, 40, Style::Vivid);
                assert!(lines.iter().all(|l| width(&l.plain()) <= 40));
            }
        });
    }

    #[test]
    fn only_a_run_of_markers_past_the_cap_is_cut() {
        let rule = "-".repeat(200);
        assert_eq!(shallow(&rule), "-".repeat(MAX_LEAD));
        assert!(matches!(shallow("> quoted\n- item\n"), Cow::Borrowed(_)));
        let deep = format!("{}x\r{}y", ">".repeat(100), "> ".repeat(40));
        assert_eq!(
            shallow(&deep),
            format!("{}x\r{}y", ">".repeat(MAX_LEAD), "> ".repeat(32))
        );
        // A rule stays a rule, and text after a long run is kept.
        assert_eq!(text(&render(&rule, 10, Style::Quiet)), ["──────────"]);
        assert_eq!(head(&"é".repeat(HEAD_BYTES)).len(), HEAD_BYTES);
        assert_eq!(
            head(&format!("a{}", "é".repeat(HEAD_BYTES))).len(),
            HEAD_BYTES - 1
        );
    }

    #[test]
    fn deep_nesting_keeps_room_for_the_text() {
        let md = format!("{}deep", "> ".repeat(500));
        let lines = render(&md, 40, Style::Quiet);
        assert!(lines.iter().all(|l| width(&l.plain()) <= 40));
        assert!(text(&lines).concat().contains("deep"));
    }

    #[test]
    fn a_first_sentence_drops_markers_and_abbreviations_dont_end_it() {
        assert_eq!(
            first_sentence("## Summary\n\n**Opened** PR #72, e.g. the `0003` fix. Then more."),
            "Opened PR #72, e.g. the 0003 fix."
        );
        assert_eq!(
            first_sentence("v0.4.1 is out. next steps"),
            "v0.4.1 is out. next steps"
        );
        assert_eq!(first_sentence("- item one\n- item two"), "item one");
        assert_eq!(first_sentence("no period here"), "no period here");
        assert_eq!(first_sentence("Done! Next."), "Done!");
    }

    #[test]
    fn plain_wrapping_ends_in_an_ellipsis_when_cut() {
        assert_eq!(
            wrap_plain("one two three four", 9, 1),
            vec!["one two…".to_owned()]
        );
        assert_eq!(wrap_plain("one two", 9, 2), vec!["one two".to_owned()]);
    }

    #[test]
    fn the_vivid_style_colours_links_code_paths_and_headings() {
        let md = "## Head\n\nsee [docs](https://example.com/d), `cargo test`, `src/theme.rs` \
                  and crates/muster-ui/src/canvas.rs:42, at https://a.io/x. and/or *it*";
        let lines = render(md, 200, Style::Vivid);
        assert_eq!(pen_of(&lines, "Head"), Pen::bold(Ink::Key));
        assert_eq!(pen_of(&lines, "docs"), Pen::new(Ink::Link).underlined());
        assert_eq!(
            pen_of(&lines, "(https://example.com/d)"),
            Pen::new(Ink::Link)
        );
        assert_eq!(
            pen_of(&lines, "cargo test"),
            Pen::new(Ink::Code).on(CODE_BG)
        );
        assert_eq!(
            pen_of(&lines, "src/theme.rs"),
            Pen::new(Ink::Path).on(CODE_BG)
        );
        assert_eq!(
            pen_of(&lines, "crates/muster-ui/src/canvas.rs:42"),
            Pen::new(Ink::Path)
        );
        assert_eq!(pen_of(&lines, "https://a.io/x"), Pen::new(Ink::Link));
        // Punctuation after an address keeps the text's pen; so does a word with a
        // slash that names no file.
        assert_eq!(pen_of(&lines, ". and/or").ink(), Ink::Fg);
        assert_eq!(pen_of(&lines, "it"), Pen::new(Ink::Fg).italic());
        assert_eq!(
            text(&lines)[1],
            "see docs (https://example.com/d), cargo test, src/theme.rs and \
             crates/muster-ui/src/canvas.rs:42, at https://a.io/x. and/or it"
        );
        // The quiet style is the gray of before.
        let quiet = render(md, 200, Style::Quiet);
        assert_eq!(text(&quiet), text(&lines));
        assert_eq!(pen_of(&quiet, "Head"), Pen::bold(Ink::Fg));
        assert_eq!(
            pen_of(&quiet, "src/theme.rs"),
            Pen::new(CODE_INK).on(CODE_BG)
        );
        assert_eq!(
            pen_of(&quiet, "(https://example.com/d)"),
            Pen::new(Ink::Fg3)
        );
    }

    #[test]
    fn paths_are_told_from_other_words() {
        for path in [
            "src/theme.rs",
            "docs/ui/",
            "Cargo.toml",
            "src/x.rs:42:7",
            "./run.sh",
        ] {
            assert!(is_path(path, false), "{path}");
        }
        for word in [
            "cargo test",
            "muster-ui",
            "0.4.1",
            "@task/m-1",
            "https://a.io",
            "a()",
        ] {
            assert!(!is_path(word, false), "{word}");
        }
        assert!(is_path("docs/ui/README.md", true));
        assert!(!is_path("and/or", true));
        assert!(!is_path("light/dark", true));
    }

    #[test]
    fn wide_characters_wrap_and_line_up_by_their_width() {
        let lines = render("日本語のテキスト です", 7, Style::Quiet);
        assert_eq!(text(&lines), ["日本語", "のテキ", "スト", "です"]);
        assert!(lines.iter().all(|l| width(&l.plain()) <= 7));
        let md = "| 名前 | state |\n|---|---|\n| 🚀 rocket | ok |\n| e\u{301}t\u{e9} | 良い |";
        let table = render(md, 40, Style::Quiet);
        let widths: Vec<usize> = text(&table).iter().map(|l| width(l)).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "{:?}",
            text(&table)
        );
        let code = render("```\n日本語日本語\n```", 6, Style::Quiet);
        assert_eq!(text(&code), [" 日本", " 語日", " 本語"]);
        assert_eq!(wrap_plain("表は日本語です", 6, 1), vec!["表は…".to_owned()]);
    }
}
