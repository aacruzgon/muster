//! The keys: what each does, and where. The view acts on a key by this table
//! ([`does`]), and every screen's key row is built from it ([`row`]), so a row can't name
//! a key that does nothing there, nor call it something else.

use crate::screens::Screen;

/// The seven views of the design, each named as its tab is: its key, then its name.
pub(crate) const TABS: [(&str, Screen); 7] = [
    ("1 Overview", Screen::Overview),
    ("2 Roadmap", Screen::Roadmap),
    ("3 Graph", Screen::Graph),
    ("4 Agents", Screen::Agents),
    ("5 Inbox", Screen::Inbox),
    ("6 Health", Screen::Health),
    ("7 Debrief", Screen::Debrief),
];

/// The tab of `screen`'s view: `4 Agents`, and its key.
pub(crate) fn tab(screen: Screen) -> (&'static str, char) {
    TABS.iter()
        .find(|(_, tab)| *tab == screen.view())
        .and_then(|(label, _)| Some((*label, label.chars().next()?)))
        .unwrap_or_default()
}

/// Quits, from anywhere: it is also taken ahead of what is queued before it.
pub(crate) const QUIT: char = 'q';

/// What the keys act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum On {
    /// The overview, in either form.
    Overview,
    /// The roadmaps: their list, or one of them.
    Roadmap,
    /// The dependency graph.
    Graph,
    /// The Agents tab.
    Agents,
    /// The inbox.
    Inbox,
    /// Health.
    Health,
    /// The debrief.
    Debrief,
    /// A task's detail.
    Task,
    /// An agent's detail.
    Agent,
    /// A task as `muster show` prints it.
    Brief,
    /// Everything that needs you.
    Queue,
    /// What people from outside wrote on a task's pull request.
    Outside,
    /// The question before every notice listed is marked read.
    Question,
}

impl On {
    /// The view `screen` is a form of, with nothing opened over it.
    pub(crate) const fn view(screen: Screen) -> Self {
        match screen.view() {
            Screen::Roadmap => Self::Roadmap,
            Screen::Graph => Self::Graph,
            Screen::Agents => Self::Agents,
            Screen::Inbox => Self::Inbox,
            Screen::Health => Self::Health,
            Screen::Debrief => Self::Debrief,
            _ => Self::Overview,
        }
    }
}

/// What a key does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Does {
    /// Shows a view.
    View(Screen),
    /// Shows the text form, or the one with pixels again.
    TextForm,
    /// Reads now, without waiting for the next poll, and draws everything again, every
    /// image included: a terminal can drop images by itself.
    ReadNow,
    /// Quits.
    Quit,
    /// Steps back; answers the question with a no.
    Back,
    /// `j` and `k` as one label.
    Move,
    /// Scrolls or selects down.
    Down,
    /// Scrolls or selects up.
    Up,
    /// `f` and `b` as one label.
    Pages,
    /// Scrolls down a page.
    PageDown,
    /// Scrolls up a page.
    PageUp,
    /// `g` and `G` as one label.
    Ends,
    /// Scrolls to the first line.
    First,
    /// Scrolls to the last line.
    Last,
    /// Opens what is selected; answers the question with a yes.
    Open,
    /// Shows what is folded, or folds it again; on the overview, everything that needs you.
    Expand,
    /// Selects the next notice to read.
    NextUnread,
    /// Marks the selected notice read, and every one below it.
    ReadToHere,
    /// Asks whether to mark every notice listed read.
    ReadAll,
    /// Groups the agents another way.
    Group,
    /// Lays the runs out by the step they are at, or shows the graph again.
    ByStep,
    /// Shows the graph of the phase or epic selected in a roadmap.
    InGraph,
    /// Shows the runs of the phase selected in a roadmap by the step they are at.
    InSteps,
    /// Shows the whole graph, or every run, again.
    WholeGraph,
    /// Shows only where the plan and the work disagree, or the plan again.
    Drift,
    /// Shows only what has changed in the plan since your last look, or the plan again.
    Changed,
    /// `[` and `]` as one label.
    Days,
    /// Shows the plan as it was a day earlier.
    Earlier,
    /// Shows it a day later, up to now.
    Later,
    /// Draws the graph a hop further.
    MoreHops,
    /// Draws it a hop less far.
    FewerHops,
    /// Draws the critical path heavy, or not.
    Critical,
    /// Shows or hides the graph's panel, on a pane that doesn't always have it.
    Panel,
    /// Shows a task as `muster show` prints it.
    Brief,
    /// Opens a task's agent.
    ItsAgent,
    /// Opens an agent's task.
    ItsTask,
    /// Reads, as you, what people from outside wrote on a task's pull request.
    Outside,
    /// Changes the task view's colours.
    Style,
    /// Answers the question with a yes.
    Yes,
    /// Answers it with a no.
    No,
}

/// A key.
struct Key {
    /// As a key row shows it.
    shown: &'static str,
    /// What the pane may send for it. Escape is no character, and `j k` two keys' label.
    typed: &'static [char],
    does: Does,
    /// What it does, as a key row says it.
    word: &'static str,
    /// Where.
    on: &'static [On],
}

const fn key(
    shown: &'static str,
    typed: &'static [char],
    does: Does,
    word: &'static str,
    on: &'static [On],
) -> Key {
    Key {
        shown,
        typed,
        does,
        word,
        on,
    }
}

/// Everywhere but in a question, which waits for its answer.
const EVERY: &[On] = &[
    On::Overview,
    On::Roadmap,
    On::Graph,
    On::Agents,
    On::Inbox,
    On::Health,
    On::Debrief,
    On::Task,
    On::Agent,
    On::Brief,
    On::Queue,
    On::Outside,
];

/// Everywhere, a question too.
const ALWAYS: &[On] = &[
    On::Overview,
    On::Roadmap,
    On::Graph,
    On::Agents,
    On::Inbox,
    On::Health,
    On::Debrief,
    On::Task,
    On::Agent,
    On::Brief,
    On::Queue,
    On::Outside,
    On::Question,
];

/// The sheets that can be many pages long.
const SHEETS: &[On] = &[On::Queue, On::Outside];

/// Every key but the views' own, which are [`TABS`]'s. A key has one meaning in one place.
const KEYS: [Key; 41] = [
    key("t", &['t'], Does::TextForm, "text form", EVERY),
    key("r", &['r'], Does::ReadNow, "read now", EVERY),
    key("q", &[QUIT], Does::Quit, "quit", ALWAYS),
    key("esc", &[], Does::Back, "back", ALWAYS),
    key("j k", &[], Does::Move, "move", ALWAYS),
    key("j", &['j'], Does::Down, "down", ALWAYS),
    key("k", &['k'], Does::Up, "up", ALWAYS),
    key(
        " ",
        &[' '],
        Does::Down,
        "down",
        &[On::Task, On::Agent, On::Brief, On::Queue, On::Outside],
    ),
    key("f b", &[], Does::Pages, "page", SHEETS),
    key("f", &['f'], Does::PageDown, "page down", SHEETS),
    key("b", &['b'], Does::PageUp, "page up", SHEETS),
    key("g G", &[], Does::Ends, "top end", SHEETS),
    key("g", &['g'], Does::First, "top", SHEETS),
    key("G", &['G'], Does::Last, "end", SHEETS),
    key(
        "↵",
        &['↵', '\r'],
        Does::Open,
        "open",
        &[On::Roadmap, On::Agents, On::Inbox, On::Question],
    ),
    key(
        "e",
        &['e'],
        Does::Expand,
        "expand",
        &[On::Roadmap, On::Graph, On::Agents, On::Inbox],
    ),
    key("e", &['e'], Does::Expand, "all of them", &[On::Overview]),
    key("n", &['n'], Does::NextUnread, "next unread", &[On::Inbox]),
    key("m", &['m'], Does::ReadToHere, "read to here", &[On::Inbox]),
    key("M", &['M'], Does::ReadAll, "all read", &[On::Inbox]),
    key("f", &['f'], Does::InGraph, "graph", &[On::Roadmap]),
    key("g", &['g'], Does::InSteps, "by step", &[On::Roadmap]),
    key("d", &['d'], Does::Drift, "drift", &[On::Roadmap]),
    key("c", &['c'], Does::Changed, "changed", &[On::Roadmap]),
    key("[ ]", &[], Does::Days, "time", &[On::Roadmap]),
    key("[", &['['], Does::Earlier, "a day back", &[On::Roadmap]),
    key("]", &[']'], Does::Later, "a day on", &[On::Roadmap]),
    key("f", &['f'], Does::WholeGraph, "all of it", &[On::Graph]),
    key("g", &['g'], Does::Group, "group", &[On::Agents]),
    key("g", &['g'], Does::ByStep, "by step", &[On::Graph]),
    key("+", &['+', '='], Does::MoreHops, "more hops", &[On::Graph]),
    key("-", &['-'], Does::FewerHops, "fewer", &[On::Graph]),
    key("c", &['c'], Does::Critical, "critical path", &[On::Graph]),
    key("p", &['p'], Does::Panel, "panel", &[On::Graph]),
    key("b", &['b'], Does::Brief, "brief", &[On::Task]),
    key("a", &['a'], Does::ItsAgent, "its agent", &[On::Task]),
    key("u", &['u'], Does::Outside, "from outside", &[On::Task]),
    key("o", &['o'], Does::ItsTask, "its task", &[On::Agent]),
    key("c", &['c'], Does::Style, "colour", &[On::Brief]),
    key("y", &['y'], Does::Yes, "yes", &[On::Question]),
    key("n", &['n'], Does::No, "no", &[On::Question]),
];

/// What `typed` does `on` what the keys act on, if anything.
pub(crate) fn does(on: On, typed: char) -> Option<Does> {
    let view = TABS.iter().find(|(label, _)| label.starts_with(typed));
    if let Some((_, screen)) = view.filter(|_| EVERY.contains(&on)) {
        return Some(Does::View(*screen));
    }
    let key = KEYS
        .iter()
        .find(|k| k.on.contains(&on) && k.typed.contains(&typed))?;
    Some(key.does)
}

/// Whether some key `does` that `on` what the keys act on.
pub(crate) fn acts(on: On, does: Does) -> bool {
    KEYS.iter().any(|k| k.does == does && k.on.contains(&on))
}

/// A key of a row that fits its pane, and what it does.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hint {
    pub(crate) key: &'static str,
    pub(crate) word: &'static str,
    /// Drawn whatever the room; the others where there is some.
    pub(crate) must: bool,
}

impl Hint {
    /// Whether it is a view's own key, `1` to `7`.
    pub(crate) fn is_tab(self) -> bool {
        self.key.starts_with(|c: char| c.is_ascii_digit())
    }
}

/// A key asked for in a row, by what it does.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Want {
    does: Does,
    must: bool,
    word: Option<&'static str>,
}

/// The key that `does`, whatever the room.
pub(crate) const fn must(does: Does) -> Want {
    Want {
        does,
        must: true,
        word: None,
    }
}

/// The key that `does`, where there is room.
pub(crate) const fn may(does: Does) -> Want {
    Want {
        does,
        must: false,
        word: None,
    }
}

impl Want {
    /// The same key, there whatever the room.
    pub(crate) const fn required(self) -> Self {
        Self { must: true, ..self }
    }

    /// With what it does put another way there.
    pub(crate) const fn saying(self, word: &'static str) -> Self {
        Self {
            word: Some(word),
            ..self
        }
    }
}

/// The keys of a row `on` what they act on, those `wanted` that do something there.
pub(crate) fn row(on: On, wanted: &[Want]) -> Vec<Hint> {
    let hint = |want: &Want| {
        if let Does::View(screen) = want.does {
            let (label, _) = tab(screen);
            let (key, _) = label.split_once(' ')?;
            return Some(Hint {
                key,
                word: screen.address().trim_start_matches('@'),
                must: want.must,
            });
        }
        let key = KEYS
            .iter()
            .find(|k| k.does == want.does && k.on.contains(&on))?;
        Some(Hint {
            key: key.shown,
            word: want.word.unwrap_or(key.word),
            must: want.must,
        })
    };
    wanted.iter().filter_map(hint).collect()
}

#[cfg(test)]
mod tests {
    use super::{ALWAYS, Does, KEYS, QUIT, TABS, does, may, must, row, tab};
    use crate::screens::Screen;

    /// A key means one thing in one place, and what a row shows is what the pane sends.
    #[test]
    fn each_key_does_one_thing_in_each_place_and_is_shown_as_it_is_typed() {
        for on in ALWAYS {
            let here = || KEYS.iter().filter(|k| k.on.contains(on));
            for key in here() {
                for typed in key.typed {
                    assert_eq!(does(*on, *typed), Some(key.does), "{on:?}: {typed:?}");
                    let same = here().filter(|k| k.typed.contains(typed)).count();
                    assert_eq!(same, 1, "{on:?}: {typed:?}");
                }
                let shown = key.shown.split(' ').filter(|_| key.shown != "esc");
                for shown in shown.filter_map(|s| s.chars().next()) {
                    assert!(does(*on, shown).is_some(), "{on:?}: {:?}", key.shown);
                }
            }
            assert_eq!(does(*on, QUIT), Some(Does::Quit));
        }
    }

    #[test]
    fn a_row_names_only_the_keys_that_act_there() {
        use super::On;
        let wanted = [must(Does::Group), may(Does::ReadNow), must(Does::Quit)];
        let keys = |on| row(on, &wanted).iter().map(|h| h.key).collect::<String>();
        assert_eq!(keys(On::Agents), "grq");
        assert_eq!(keys(On::Health), "rq");
        assert_eq!(keys(On::Question), "q");
        for (label, screen) in TABS {
            let (named, key) = tab(screen.text_form());
            assert_eq!(named, label);
            assert_eq!(does(On::Health, key), Some(Does::View(screen)));
            assert_eq!(does(On::Question, key), None);
        }
        assert_eq!(tab(Screen::Agents), ("4 Agents", '4'));
    }
}
