//! What people from outside wrote on a task's pull request, which `musterd` gives only to a
//! person: read as `<machine>:human`, when you press the key and at no other time, on a thread
//! of its own. The text stays here: no [`crate::snapshot::Snapshot`] holds it, and it is dropped
//! once its sheet is closed.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use muster::client::{Client, ClientError};
use muster_api::NoteView;
use muster_core::TaskId;

use crate::focus::is_outside;
use crate::screens::outside::Reading;

/// The notes from outside on a task, or why they weren't read, in words.
pub(crate) type Read = Result<Vec<NoteView>, String>;

/// The reader, and what its sheet shows.
#[derive(Debug, Default)]
pub(crate) struct Outside {
    /// None with no server to read, and in a worker's environment.
    reader: Option<Reader>,
    /// The task whose sheet is open, and its text once it has come.
    shown: Option<(TaskId, Option<Read>)>,
}

#[derive(Debug)]
struct Reader {
    ask: Sender<TaskId>,
    answers: Receiver<(TaskId, Read)>,
}

impl Outside {
    /// Starts the thread, which reads as `client`: you.
    pub(crate) fn start(client: Client) -> Self {
        Self::with(move |id| match client.task_detail_with_outside(id, false) {
            Ok(detail) => {
                let mut notes = detail.notes.unwrap_or_default();
                notes.retain(is_outside);
                Ok(notes)
            }
            Err(ClientError::Server(problem)) => Err(problem.detail().to_owned()),
            Err(e) => Err(e.to_string()),
        })
    }

    /// Starts the thread with `read` to read a task's.
    pub(crate) fn with(mut read: impl FnMut(&TaskId) -> Read + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel::<TaskId>();
        let (tx, answers) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(id) = asked.recv() {
                let read = read(&id);
                if tx.send((id, read)).is_err() {
                    return;
                }
            }
        });
        Self {
            reader: Some(Reader { ask, answers }),
            shown: None,
        }
    }

    /// Opens task `id`'s sheet, or reads it again, and asks for its text.
    pub(crate) fn ask(&mut self, id: &TaskId) {
        if self.shown.as_ref().is_none_or(|(shown, _)| shown != id) {
            self.shown = Some((id.clone(), None));
        }
        if let Some(reader) = &self.reader {
            // The reader is gone only when the loop is ending.
            let _ = reader.ask.send(id.clone());
        }
    }

    /// Takes what has been read since the last turn; whether the open sheet's text came. What
    /// was read for a sheet closed meanwhile is dropped.
    pub(crate) fn take(&mut self) -> bool {
        let mut came = false;
        loop {
            let next = self.reader.as_ref().and_then(|r| r.answers.try_recv().ok());
            let Some((id, read)) = next else {
                return came;
            };
            if let Some((shown, text)) = &mut self.shown
                && *shown == id
            {
                *text = Some(read);
                came = true;
            }
        }
    }

    /// The sheet is closed: its text goes.
    pub(crate) fn close(&mut self) {
        self.shown = None;
    }

    /// Whether the open sheet's text is still to come.
    pub(crate) const fn waiting(&self) -> bool {
        self.reader.is_some() && matches!(self.shown, Some((_, None)))
    }

    /// What the sheet shows.
    pub(crate) fn reading(&self) -> Reading<'_> {
        match &self.shown {
            Some((_, Some(Ok(notes)))) => Reading::Read(notes),
            Some((_, Some(Err(why)))) => Reading::Failed(why),
            _ if self.reader.is_some() => Reading::Asked,
            _ => Reading::Nobody,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{NoteView, Outside, Read, Reading, TaskId};

    fn id(text: &str) -> TaskId {
        text.parse().expect("an id")
    }

    /// A note from outside on `id`, as a person is given it.
    fn given(id: &TaskId) -> Read {
        let note = serde_json::json!({
            "task": id, "author": "pc:ci-reporter", "kind": "outside", "body": "text",
            "created_at": "2026-12-29T22:10:00Z"
        });
        Ok(vec![
            serde_json::from_value::<NoteView>(note).expect("a note"),
        ])
    }

    /// Waits for the open sheet's text.
    fn came(outside: &mut Outside) {
        let end = Instant::now() + Duration::from_secs(20);
        while !outside.take() {
            assert!(Instant::now() < end, "no answer");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What was read for a sheet closed meanwhile never shows, on another's or on its own.
    #[test]
    fn a_closed_sheets_text_is_dropped() {
        let mut outside = Outside::with(given);
        outside.ask(&id("app-1"));
        assert!(outside.waiting());
        assert!(matches!(outside.reading(), Reading::Asked));
        outside.close();
        assert!(!outside.waiting());
        outside.ask(&id("app-2"));
        came(&mut outside);
        let Reading::Read([note]) = outside.reading() else {
            panic!("{:?}", outside.reading());
        };
        assert_eq!(note.task, id("app-2"));
        outside.close();
        assert!(matches!(outside.reading(), Reading::Asked), "the text goes");
    }

    #[test]
    fn a_failed_read_says_why_and_with_no_reader_nothing_is_asked() {
        let mut outside = Outside::with(|_| Err("only a person may".to_owned()));
        outside.ask(&id("app-1"));
        came(&mut outside);
        assert!(matches!(
            outside.reading(),
            Reading::Failed("only a person may")
        ));
        let mut nobody = Outside::default();
        nobody.ask(&id("app-1"));
        assert!(!nobody.waiting());
        assert!(matches!(nobody.reading(), Reading::Nobody));
    }
}
