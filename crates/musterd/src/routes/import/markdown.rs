//! A plan written in Markdown as one new project (docs/cli-and-api.md, "Markdown plans").
//!
//! The plan's own marks decide what is a task. If it has a checkbox anywhere, its tasks are
//! the checklist items and the headings that have one; otherwise they are its numbered steps.
//! A heading with tasks under it is an epic, and all other text is somebody's body, or is
//! reported as left out.

use core::ops::Range;
use std::collections::BTreeSet;

use muster_core::{Closure, LinkKind, Outcome, Priority, ProjectName, TaskId, TaskKind, TaskState};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::draft::{Converted, Draft, Drafted, Fitted, fit, named, one_line};
use super::{bad_input, refused};
use crate::error::ApiResult;

/// The most bytes of spaces and of quote and list markers a line may begin with. The parser's
/// work on a line of text grows with the lists and quotes open at it: half a megabyte of markers
/// on one line and as much text in short lines after it takes minutes. This keeps it to 128.
const MAX_LEAD: usize = 128;

/// The plan's text.
///
/// # Errors
/// When it isn't UTF-8, or a line nests deeper than any plan does.
pub(super) fn read(bytes: &[u8]) -> ApiResult<&str> {
    let text = core::str::from_utf8(bytes).map_err(|e| {
        let line = bytes[..e.valid_up_to()].split(|b| *b == b'\n').count();
        refused(line, "the plan isn't UTF-8 text")
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (i, line) in text.lines().enumerate() {
        if lead(line) > MAX_LEAD {
            let why = format!("begins with more than {MAX_LEAD} spaces and list or quote markers");
            return Err(refused(i + 1, why));
        }
    }
    Ok(text)
}

/// How many bytes of spaces, quote marks and list markers, numbered ones included, `line`
/// begins with. A rule across the page (`-----`) opens nothing.
fn lead(line: &str) -> usize {
    let mut rest = line;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '>']);
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let after = if digits > 0 {
            rest[digits..].strip_prefix(['.', ')'])
        } else {
            rest.strip_prefix(['-', '*', '+'])
        };
        match after {
            Some(after) if after.starts_with([' ', '\t']) => rest = after,
            _ => return line.len() - rest.len(),
        }
    }
}

/// The bytes of the YAML front matter `text` begins with, or 0: a rule, a `key:` right after it,
/// and a closing rule with no blank line before it. The parser's own option for it takes any two rules of a plan for one, and
/// the section between them with it.
fn front_matter(text: &str) -> usize {
    let mut lines = text.split_inclusive('\n');
    let mut end = match lines.next() {
        Some(first) if first.trim_end() == "---" => first.len(),
        _ => return 0,
    };
    for (i, line) in lines.enumerate() {
        end += line.len();
        let key = line.split_once(':').map_or("", |(key, _)| key);
        let is_key = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
        let starts = !key.is_empty() && key.chars().all(is_key);
        // A blank line is a plan's, whose section after a rule may well begin `Note:`.
        if (i == 0 && !starts) || line.trim().is_empty() {
            return 0;
        }
        if line.trim_end() == "---" {
            return end;
        }
    }
    0
}

/// A checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Open,
    Done,
}

impl Mark {
    fn state(self) -> TaskState {
        match self {
            Self::Open => TaskState::Open,
            Self::Done => TaskState::Closed(Closure {
                outcome: Outcome::Done,
                report: Some("Checked off in the imported plan.".to_owned()),
            }),
        }
    }
}

/// The first words of an item or a heading.
#[derive(Debug, Default)]
struct Label {
    /// Where its text is in the source, without a checkbox. Empty if it has none.
    source: Range<usize>,
    /// The text as it reads, code still in its backticks.
    text: String,
    /// How much of `text` is a bold beginning, once it has ended.
    bold: Option<usize>,
    /// Whether it is only a link to one of the plan's own headings, as in a table of contents.
    contents: bool,
}

impl Label {
    fn add(&mut self, text: &str, at: &Range<usize>) {
        self.reach(at);
        self.text.push_str(text);
    }

    fn reach(&mut self, at: &Range<usize>) {
        if self.source.is_empty() {
            self.source = at.clone();
        } else {
            self.source.end = self.source.end.max(at.end);
        }
    }

    /// What names the task: a bold beginning set off as a name (`**Relay:** fix it`), or all
    /// of it.
    fn name(&self) -> &str {
        let Some((bold, rest)) = self.bold.and_then(|end| self.text.split_at_checked(end)) else {
            return &self.text;
        };
        let bold = bold.trim();
        let named = bold.strip_suffix([':', '.']).unwrap_or(bold);
        let set_off = named.len() < bold.len()
            || rest.trim_start().starts_with([':', '—', '–', '('])
            || rest.starts_with(" - ");
        if set_off && !named.trim().is_empty() {
            named.trim()
        } else {
            &self.text
        }
    }
}

/// A heading outside any list or quote.
#[derive(Debug)]
struct Heading {
    at: Range<usize>,
    level: HeadingLevel,
    label: Label,
    mark: Option<Mark>,
}

/// A list item outside any quote.
#[derive(Debug)]
struct Item {
    at: Range<usize>,
    label: Label,
    mark: Option<Mark>,
    /// Its list, and its number there if the list is numbered.
    list: usize,
    number: Option<u64>,
    /// Whether its list is in no other item.
    outer: bool,
    /// Whether an item around it has a checkbox.
    within: bool,
    /// How far its text is indented, which its other lines share.
    indent: usize,
}

/// The headings and list items of a plan, each in the order of the source.
#[derive(Debug, Default)]
struct Outline {
    headings: Vec<Heading>,
    items: Vec<Item>,
}

/// Which label the inline text being read belongs to.
enum Reading {
    Nothing,
    Heading,
    /// The item on top of the stack, up to the end of its first paragraph.
    Item,
}

/// Reads a plan's [`Outline`] from the parser's events.
#[derive(Default)]
struct Reader {
    outline: Outline,
    /// The open lists: which each is, and the number of its next item.
    lists: Vec<(usize, Option<u64>)>,
    seen_lists: usize,
    /// The open items, and whether the first paragraph of each has ended.
    open: Vec<(usize, bool)>,
    quotes: usize,
    in_heading: bool,
    /// Whether the text is inside a link to one of the plan's headings.
    in_contents: bool,
    /// Whether a bold beginning is open.
    in_bold: bool,
}

impl Reader {
    fn reading(&self) -> Reading {
        if self.quotes > 0 {
            Reading::Nothing
        } else if self.in_heading {
            Reading::Heading
        } else if let Some((_, false)) = self.open.last() {
            Reading::Item
        } else {
            Reading::Nothing
        }
    }

    fn label(&mut self) -> Option<&mut Label> {
        match self.reading() {
            Reading::Nothing => None,
            Reading::Heading => self.outline.headings.last_mut().map(|h| &mut h.label),
            Reading::Item => {
                let (item, _) = *self.open.last()?;
                Some(&mut self.outline.items[item].label)
            }
        }
    }

    fn text(&mut self, text: &str, at: &Range<usize>) {
        let in_contents = self.in_contents;
        if let Some(label) = self.label() {
            if !text.trim().is_empty() {
                label.contents = in_contents && (label.contents || label.text.is_empty());
            }
            label.add(text, at);
        }
    }

    /// A block has begun or ended, so the innermost item's first paragraph is over.
    fn block(&mut self) {
        if let Some((_, over)) = self.open.last_mut() {
            *over = true;
        }
    }

    fn start(&mut self, tag: &Tag<'_>, at: Range<usize>, source: &Source<'_>) {
        match tag {
            // The first paragraph of an item is its label, and a second one finds it over.
            Tag::Paragraph => {}
            // One that starts an item is its label too.
            Tag::Heading { level, .. } => {
                if self.quotes == 0 && self.open.is_empty() {
                    self.in_heading = true;
                    self.outline.headings.push(Heading {
                        at,
                        level: *level,
                        label: Label::default(),
                        mark: None,
                    });
                }
            }
            Tag::BlockQuote(_) => {
                self.block();
                self.quotes += 1;
            }
            Tag::List(first) => {
                self.block();
                self.lists.push((self.seen_lists, *first));
                self.seen_lists += 1;
            }
            Tag::Item => self.item(at, source),
            Tag::Strong => {
                if let Some(label) = self.label() {
                    let first = label.text.is_empty();
                    label.reach(&at);
                    self.in_bold = first;
                }
            }
            Tag::Link { dest_url, .. } => {
                self.in_contents = dest_url.starts_with('#');
                self.reach(&at);
            }
            Tag::Emphasis | Tag::Strikethrough | Tag::Image { .. } => self.reach(&at),
            _ => self.block(),
        }
    }

    fn reach(&mut self, at: &Range<usize>) {
        if let Some(label) = self.label() {
            label.reach(at);
        }
    }

    fn item(&mut self, at: Range<usize>, source: &Source<'_>) {
        let Some((list, next)) = self.lists.last_mut() else {
            return;
        };
        let (list, number) = (*list, *next);
        *next = number.map(|n| n.saturating_add(1));
        if self.quotes > 0 {
            return;
        }
        let around = self.open.last().map(|(item, _)| &self.outline.items[*item]);
        let within = around.is_some_and(|item| item.within || item.mark.is_some());
        // The marker (`-`, `12.`) and the space after it, from the start of the line.
        let line = source.lines[source.line(at.start) - 1];
        let marker = source.text[at.start..]
            .find([' ', '\t', '\n'])
            .map_or(0, |end| end + 1);
        self.outline.items.push(Item {
            indent: at.start - line + marker,
            at,
            label: Label::default(),
            mark: None,
            list,
            number,
            outer: self.open.is_empty(),
            within,
        });
        self.open.push((self.outline.items.len() - 1, false));
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.block(),
            TagEnd::Heading(_) => {
                self.in_heading = false;
                self.block();
            }
            TagEnd::BlockQuote(_) => self.quotes = self.quotes.saturating_sub(1),
            TagEnd::List(_) => {
                self.lists.pop();
            }
            TagEnd::Item if self.quotes == 0 => {
                self.open.pop();
            }
            TagEnd::Strong if self.in_bold => {
                self.in_bold = false;
                if let Some(label) = self.label() {
                    label.bold = Some(label.text.len());
                }
            }
            TagEnd::Link => self.in_contents = false,
            _ => {}
        }
    }

    fn read(mut self, source: &Source<'_>) -> Outline {
        let options =
            Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
        let front = front_matter(source.text);
        let plan = Parser::new_ext(&source.text[front..], options).into_offset_iter();
        for (event, at) in plan {
            let at = at.start + front..at.end + front;
            match event {
                Event::Start(tag) => self.start(&tag, at, source),
                Event::End(tag) => self.end(tag),
                Event::Text(text) => self.text(&text, &at),
                Event::Code(code) => self.text(&format!("`{code}`"), &at),
                Event::SoftBreak | Event::HardBreak => self.text(" ", &at),
                Event::InlineHtml(html) => self.text(&html, &at),
                Event::TaskListMarker(done) => {
                    if self.quotes == 0
                        && let Some((item, _)) = self.open.last()
                    {
                        self.outline.items[*item].mark =
                            Some(if done { Mark::Done } else { Mark::Open });
                    }
                }
                _ => self.block(),
            }
        }
        for heading in &mut self.outline.headings {
            heading.unmark(source.text);
        }
        self.outline
    }
}

impl Heading {
    /// Takes a checkbox off the heading's label. Markdown has none in a heading, so it is read
    /// as text.
    fn unmark(&mut self, source: &str) {
        let label = &mut self.label;
        for (box_, mark) in [
            ("[ ] ", Mark::Open),
            ("[x] ", Mark::Done),
            ("[X] ", Mark::Done),
        ] {
            if source[label.source.clone()].starts_with(box_)
                && let Some(text) = label.text.strip_prefix(box_)
            {
                label.text = text.to_owned();
                label.source.start += box_.len();
                label.bold = None;
                self.mark = Some(mark);
                return;
            }
        }
    }
}

/// The source, by lines.
struct Source<'a> {
    text: &'a str,
    /// Where each line starts.
    lines: Vec<usize>,
}

impl<'a> Source<'a> {
    fn new(text: &'a str) -> Self {
        let after = text.match_indices('\n').map(|(end, _)| end + 1);
        Self {
            text,
            lines: core::iter::once(0).chain(after).collect(),
        }
    }

    /// The number of the line that holds `at`, from 1.
    fn line(&self, at: usize) -> usize {
        self.lines.partition_point(|start| *start <= at)
    }

    /// The text of the lines that begin in `within`, without those that begin in one of
    /// `cuts`, which are in order, and without up to `indent` of each line's indentation. The
    /// blank lines around a cut become one gap.
    fn text(&self, within: Range<usize>, cuts: &[Range<usize>], indent: usize) -> String {
        let mut out: Vec<&str> = Vec::new();
        let mut cuts = cuts.iter().peekable();
        let mut closing = false;
        let first = self.lines.partition_point(|start| *start < within.start);
        for (i, start) in self.lines.iter().enumerate().skip(first) {
            if *start >= within.end {
                break;
            }
            let end = self.lines.get(i + 1).copied().unwrap_or(self.text.len());
            let line = self.text[*start..end.min(within.end)].trim_end();
            let begins = start + (line.len() - line.trim_start().len());
            while cuts.next_if(|cut| cut.end <= begins).is_some() {}
            if cuts.peek().is_some_and(|cut| cut.contains(&begins)) {
                closing = true;
                continue;
            }
            if line.is_empty() && closing && out.last().is_some_and(|last| last.is_empty()) {
                continue;
            }
            closing = false;
            let spare = line
                .bytes()
                .take(indent)
                .take_while(u8::is_ascii_whitespace)
                .count();
            out.push(&line[spare..]);
        }
        let blank = |line: &&&str| line.is_empty();
        let from = out.iter().take_while(blank).count();
        let to = out.len() - out.iter().rev().take_while(blank).count();
        out.get(from..to).unwrap_or_default().join("\n")
    }

    /// The end of the last line that `at` reaches into.
    fn end_of_line(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |end| at + end + 1)
    }
}

/// One task of the plan, or an epic.
struct Entry {
    at: Range<usize>,
    /// The heading it is under, or its own if it is an epic.
    heading: Option<usize>,
    what: What,
}

enum What {
    Epic,
    /// A heading with a checkbox.
    Section(Mark),
    Item {
        item: usize,
        mark: Mark,
    },
}

/// The project a plan makes.
///
/// # Errors
/// A plan with no tasks, a task with no title, or one over an import's limits.
pub(super) fn convert(text: &str, mut draft: Draft) -> ApiResult<Converted> {
    let source = Source::new(text);
    let outline = Reader::default().read(&source);
    let plan = Plan::new(&source, &outline);
    if plan.entries.is_empty() {
        return Err(bad_input(
            "the plan has no tasks. A task is a checklist item (`- [ ] title`), a heading with \
             a checkbox (`## [ ] title`) or, in a plan with no checkbox, a numbered step \
             (`1. title`)",
        ));
    }
    let mut epics: Vec<Option<TaskId>> = vec![None; outline.headings.len()];
    let mut step: Option<Step> = None;
    for entry in &plan.entries {
        let line = source.line(entry.at.start);
        let id = draft.task(line, plan.task(entry).map_err(|why| refused(line, why))?)?;
        let parent = match entry.what {
            What::Epic => entry.heading.and_then(|h| plan.parents[h]),
            _ => entry.heading,
        };
        if let Some(epic) = parent.and_then(|h| epics[h].as_ref()) {
            draft.link(line, LinkKind::ParentOf, epic, &id)?;
        }
        match entry.what {
            What::Epic => {
                if let Some(h) = entry.heading {
                    epics[h] = Some(id);
                }
            }
            What::Section(_) => {}
            What::Item { item, .. } => {
                let item = &outline.items[item];
                let Some(number) = item.number else {
                    continue;
                };
                let this = Step {
                    heading: entry.heading,
                    list: item.list,
                    number,
                    id,
                };
                if let Some(before) = step.filter(|before| before.leads_to(&this)) {
                    draft.link(line, LinkKind::Blocks, &before.id, &this.id)?;
                }
                step = Some(this);
            }
        }
    }
    plan.report(&mut draft);
    let name = outline
        .headings
        .iter()
        .find(|h| h.level == HeadingLevel::H1)
        .and_then(|h| ProjectName::new(one_line(&h.label.text)).ok());
    draft.finish(name)
}

/// A numbered task, which the next one waits for.
struct Step {
    heading: Option<usize>,
    list: usize,
    number: u64,
    id: TaskId,
}

impl Step {
    /// Whether `next` comes after this step: in the same list, or in one that goes on with its
    /// numbers under the same heading, since text between two steps ends a list.
    fn leads_to(&self, next: &Self) -> bool {
        self.list == next.list
            || (self.heading == next.heading && self.number.checked_add(1) == Some(next.number))
    }
}

/// What of an outline is a task.
struct Plan<'a> {
    source: &'a Source<'a>,
    outline: &'a Outline,
    /// The heading each heading is under.
    parents: Vec<Option<usize>>,
    /// Where the text of each heading ends: at the next heading, or for one that is a task
    /// where its whole part of the plan does.
    ends: Vec<usize>,
    /// The heading whose text each one is: itself, or the task whose body it is only text in.
    owners: Vec<usize>,
    /// The epics and tasks, in the order of the source.
    entries: Vec<Entry>,
}

impl<'a> Plan<'a> {
    fn new(source: &'a Source<'a>, outline: &'a Outline) -> Self {
        let headings = &outline.headings;
        let checked = headings.iter().any(|h| h.mark.is_some())
            || outline.items.iter().any(|item| item.mark.is_some());

        let mut parents = vec![None; headings.len()];
        let mut ends: Vec<usize> = (0..headings.len())
            .map(|h| {
                headings
                    .get(h + 1)
                    .map_or(source.text.len(), |n| n.at.start)
            })
            .collect();
        let mut owners: Vec<usize> = (0..headings.len()).collect();
        let mut around: Vec<usize> = Vec::new();
        for (h, heading) in headings.iter().enumerate() {
            while around
                .last()
                .is_some_and(|last| headings[*last].level >= heading.level)
            {
                around.pop();
            }
            match around.last() {
                // Under a task: more of its body, and nothing is under this heading.
                Some(last) if headings[*last].mark.is_some() => {
                    ends[*last] = ends[h];
                    owners[h] = *last;
                }
                last => {
                    parents[h] = last.copied();
                    around.push(h);
                }
            }
        }

        let mut plan = Self {
            source,
            outline,
            parents,
            ends,
            owners,
            entries: Vec::new(),
        };
        plan.find(checked);
        plan
    }

    /// The heading that `at` is under, those that are only text aside.
    fn heading_of(&self, at: usize) -> Option<usize> {
        let after = self.outline.headings.partition_point(|h| h.at.start <= at);
        after.checked_sub(1).map(|h| self.owners[h])
    }

    fn find(&mut self, checked: bool) {
        let headings = &self.outline.headings;
        let mut found = Vec::new();
        for (h, heading) in headings.iter().enumerate() {
            if let Some(mark) = heading.mark
                && self.owners[h] == h
            {
                found.push(Entry {
                    at: heading.at.start..self.ends[h],
                    heading: self.parents[h],
                    what: What::Section(mark),
                });
            }
        }
        for (i, item) in self.outline.items.iter().enumerate() {
            let mark = match item.mark {
                Some(mark) if !item.within => mark,
                None if !checked && item.outer && item.number.is_some() && !item.label.contents => {
                    Mark::Open
                }
                _ => continue,
            };
            let heading = self.heading_of(item.at.start);
            if heading.is_some_and(|h| headings[h].mark.is_some()) {
                continue;
            }
            found.push(Entry {
                at: item.at.clone(),
                heading,
                what: What::Item { item: i, mark },
            });
        }
        let mut epics = BTreeSet::new();
        for entry in &found {
            let mut heading = entry.heading;
            while let Some(h) = heading
                && epics.insert(h)
            {
                heading = self.parents[h];
            }
        }
        found.extend(epics.into_iter().map(|h| Entry {
            at: headings[h].at.start..self.ends[h],
            heading: Some(h),
            what: What::Epic,
        }));
        found.sort_by_key(|entry| entry.at.start);
        self.entries = found;
    }

    /// The tasks that start within `at`, as the parts of the source they take up.
    fn tasks_in(&self, at: &Range<usize>) -> Vec<Range<usize>> {
        let from = self.entries.partition_point(|e| e.at.start < at.start);
        self.entries[from..]
            .iter()
            .take_while(|e| e.at.start < at.end)
            .filter(|e| !matches!(e.what, What::Epic))
            .map(|e| e.at.clone())
            .collect()
    }

    fn task(&self, entry: &Entry) -> Result<Drafted, String> {
        let headings = &self.outline.headings;
        let (label, named, state, kind) = match entry.what {
            What::Epic => {
                let heading = &headings[entry.heading.ok_or("an epic with no heading")?];
                let state = self.epic_state(entry);
                (&heading.label, heading.at.end, state, TaskKind::Epic)
            }
            What::Section(mark) => {
                let h = headings.partition_point(|h| h.at.start < entry.at.start);
                (
                    &headings[h].label,
                    headings[h].at.end,
                    mark.state(),
                    TaskKind::Task,
                )
            }
            What::Item { item, mark } => {
                let label = &self.outline.items[item].label;
                (label, 0, mark.state(), TaskKind::Task)
            }
        };
        let (title, cut) = match fit(label.name())? {
            Fitted::Whole(title) => (title, false),
            Fitted::Cut(title) => (title, true),
        };
        let mut acceptance = Vec::new();
        let (cuts, indent) = match entry.what {
            What::Epic => (self.tasks_in(&entry.at), 0),
            What::Section(_) => (self.criteria(&entry.at, &mut acceptance), 0),
            What::Item { item, .. } => {
                let inside = entry.at.start + 1..entry.at.end;
                let cuts = self.criteria(&inside, &mut acceptance);
                (cuts, self.outline.items[item].indent)
            }
        };
        let first = &self.source.text[label.source.clone()];
        // A heading may have a line under it that makes it one.
        let line = self.source.end_of_line(label.source.end);
        let rest = line.max(named)..entry.at.end;
        let rest = self.source.text(rest, &cuts, indent);
        // The title already says the first line, unless it left some of it out.
        let body = if !cut && one_line(first) == title.as_str() {
            rest
        } else {
            let first: Vec<&str> = first.lines().map(str::trim).collect();
            format!("{}\n\n{rest}", first.join("\n"))
                .trim_end()
                .to_owned()
        };
        Ok(Drafted {
            title,
            body,
            kind,
            priority: Priority::DEFAULT,
            state,
            labels: BTreeSet::new(),
            acceptance,
            defer_until: None,
            created_by: None,
        })
    }

    /// An epic is closed if every task under it is checked off.
    fn epic_state(&self, epic: &Entry) -> TaskState {
        let under = |mut heading: Option<usize>| {
            while let Some(h) = heading {
                if epic.heading == Some(h) {
                    return true;
                }
                heading = self.parents[h];
            }
            false
        };
        let from = self
            .entries
            .partition_point(|e| e.at.start <= epic.at.start);
        let open = self.entries[from..]
            .iter()
            .take_while(|e| under(e.heading))
            .any(|e| {
                matches!(
                    e.what,
                    What::Section(Mark::Open)
                        | What::Item {
                            mark: Mark::Open,
                            ..
                        }
                )
            });
        if open {
            TaskState::Open
        } else {
            Mark::Done.state()
        }
    }

    /// The checklist within `at` as acceptance criteria, and the lines they take up.
    fn criteria(&self, at: &Range<usize>, criteria: &mut Vec<String>) -> Vec<Range<usize>> {
        let items = &self.outline.items;
        let from = items.partition_point(|item| item.at.start < at.start);
        let mut cuts = Vec::new();
        for item in items[from..]
            .iter()
            .take_while(|item| item.at.start < at.end)
        {
            let Some(mark) = item.mark else {
                continue;
            };
            let mut text = one_line(&self.source.text[item.label.source.clone()]);
            if text.is_empty() {
                continue;
            }
            if mark == Mark::Done {
                text.push_str(" (checked off in the plan)");
            }
            criteria.push(text);
            cuts.push(item.at.start..self.source.end_of_line(item.label.source.end));
        }
        cuts
    }

    /// Tells `draft` which text is no part of any task or epic.
    fn report(&self, draft: &mut Draft) {
        let headings = &self.outline.headings;
        let top = 0..headings
            .first()
            .map_or(self.source.text.len(), |h| h.at.start);
        let tasks = self.tasks_in(&top);
        if !self.source.text(top, &tasks, 0).is_empty() {
            draft.leave_out(1, "the text under no heading");
        }
        let kept: BTreeSet<usize> = self
            .entries
            .iter()
            .filter(|e| matches!(e.what, What::Epic))
            .filter_map(|e| e.heading)
            .collect();
        for (h, heading) in headings.iter().enumerate() {
            let above = self.parents[h].is_none_or(|parent| kept.contains(&parent));
            if above && !kept.contains(&h) && self.owners[h] == h && heading.mark.is_none() {
                let what = format!(
                    "{:?}, which has no tasks",
                    named(&one_line(&heading.label.text))
                );
                draft.leave_out(self.source.line(heading.at.start), &what);
            }
        }
    }
}
