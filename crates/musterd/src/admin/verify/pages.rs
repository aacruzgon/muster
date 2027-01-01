//! Tables read a page at a time: an answer is at most 16 MiB
//! ([`crate::admin::sql::MAX_ANSWER`]), which held some 17,000 tasks by an estimate, and a database
//! may hold 500,000 (N4).
//!
//! **A page** is the records after the last one read, in key order: `FROM task:['uwb', 100]>..`
//! with a `LIMIT`, which SurrealDB 4.0.1 reads from the cursor on in that order, as it does for the
//! export (docs/data-model.md, "A range scan has no order"). An `ORDER BY` would sort the rest of
//! the table for every page. An answer that is still too long, which takes records far larger than
//! any the store writes, is asked for again at half the size. One record longer than an answer is an
//! error that names it.
//!
//! **No snapshot.** `/sql` can't hold a transaction from one request to the next, and each statement
//! outside one reads its own snapshot, so `verify` has never seen a table and its events at one
//! moment. It needs a database that nothing writes to, and has one: `restore-test` starts it, and
//! `musterd admin verify` holds the admin lock, so no `musterd` ran in the runtime directories it
//! looks in when it began, and none starts in its own. Then every read sees the same database,
//! however many there are. The history check still counts the tasks it reads, so a task that came
//! meanwhile, or that a page left out, is an error and not a pass.
//!
//! **The statement cache.** 4.0.1 keeps the compiled form of a statement only if all that changes
//! in it is a record it reads from, `FROM $id`, or the key of one (its `exec/vm/serve.rs`,
//! `kept_for_requests`). A range or a `WHERE` with a cursor is compiled for each request whether
//! the cursor is a variable or a literal, and isn't kept, so it takes no place in the cache either.
//! The cursors here are literals. A page is large enough that compiling its statement costs little
//! beside reading it.

use serde_json::Value;

use super::{VerifyError, first};
use crate::admin::sql::{Sql, SqlError};

/// How many tasks a page of a walk over all of them holds. What is read of each, and beside it,
/// comes to some 500 bytes.
pub(super) const TASKS: usize = 1000;

/// How many events one query reads, at some 200 bytes each.
const EVENTS: usize = 5000;

pub(super) fn array(value: &Value) -> Result<&[Value], VerifyError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(VerifyError::Answer)
}

/// The rows of `query`, given the columns it selects and how many rows it may ask for: `limit`,
/// which is halved for good when the answer is too long. One row that is too long is
/// [`VerifyError::TooLong`], which names it: its `id` alone is asked for.
async fn rows(
    sql: &Sql,
    limit: &mut usize,
    columns: &str,
    query: impl Fn(&str, usize) -> String,
) -> Result<Vec<Value>, VerifyError> {
    loop {
        // `LIMIT 0` answers no row, which reads as the end of the table.
        if *limit == 0 {
            return Err(VerifyError::Answer);
        }
        match first(sql, &query(columns, *limit)).await {
            Err(VerifyError::Sql(SqlError::TooLarge)) if *limit > 1 => *limit /= 2,
            Err(VerifyError::Sql(source @ SqlError::TooLarge)) => {
                let named = first(sql, &query("id", 1)).await?;
                let row = array(&named)?.first().ok_or(VerifyError::Answer)?;
                let record = text(row, "id")?.to_owned();
                return Err(VerifyError::TooLong { record, source });
            }
            Ok(Value::Array(rows)) => return Ok(rows),
            Ok(_) => return Err(VerifyError::Answer),
            Err(error) => return Err(error),
        }
    }
}

/// A row's text at `key`.
fn text<'a>(row: &'a Value, key: &str) -> Result<&'a str, VerifyError> {
    row.get(key)
        .and_then(Value::as_str)
        .ok_or(VerifyError::Answer)
}

/// A table's records in key order, a page at a time.
#[derive(Debug)]
pub(super) struct Pages {
    table: &'static str,
    /// What is read of each record, its `id` first.
    columns: String,
    condition: Option<&'static str>,
    limit: usize,
    /// The last record read.
    after: Option<String>,
    ended: bool,
}

impl Pages {
    /// The `columns` of every record of `table`, its `id` before them, at most `limit` to a page.
    pub(super) fn new(table: &'static str, columns: &'static str, limit: usize) -> Self {
        Self {
            table,
            columns: format!("id, {columns}"),
            condition: None,
            limit,
            after: None,
            ended: false,
        }
    }

    /// Only of the records that meet `condition`.
    pub(super) fn with(mut self, condition: &'static str) -> Self {
        self.condition = Some(condition);
        self
    }

    fn query(&self, columns: &str, limit: usize) -> String {
        let from = match &self.after {
            None => format!("{}:..", self.table),
            Some(id) => format!("{id}>.."),
        };
        let condition = self
            .condition
            .map_or_else(String::new, |condition| format!(" WHERE {condition}"));
        format!("SELECT {columns} FROM {from}{condition} LIMIT {limit}")
    }

    /// The next page, which has a row, or `None` after the last.
    pub(super) async fn next(&mut self, sql: &Sql) -> Result<Option<Vec<Value>>, VerifyError> {
        if self.ended {
            return Ok(None);
        }
        let mut limit = self.limit;
        let rows = rows(sql, &mut limit, &self.columns, |columns, limit| {
            self.query(columns, limit)
        })
        .await?;
        self.limit = limit;
        self.ended = rows.len() < limit;
        let Some(last) = rows.last() else {
            return Ok(None);
        };
        let last = Some(text(last, "id")?.to_owned());
        // An id that didn't read back as itself could give the same page for ever.
        if last == self.after {
            return Err(VerifyError::Answer);
        }
        self.after = last;
        Ok(Some(rows))
    }
}

/// The ids from a page's first record to its last.
#[derive(Debug, Clone, Copy)]
pub(super) struct Range<'a> {
    first: &'a str,
    last: &'a str,
}

impl<'a> Range<'a> {
    pub(super) fn of(page: &'a [Value]) -> Result<Self, VerifyError> {
        let (Some(first), Some(last)) = (page.first(), page.last()) else {
            return Err(VerifyError::Answer);
        };
        Ok(Self {
            first: text(first, "id")?,
            last: text(last, "id")?,
        })
    }

    /// The condition that `field` is one of them.
    pub(super) fn holds(self, field: &str) -> String {
        format!("{field} >= {} AND {field} <= {}", self.first, self.last)
    }
}

/// A page of the events of the tasks of `range`, in the order of `event_task`.
pub(super) fn events_query(
    range: Range<'_>,
    columns: &str,
    verbs: &[&str],
    limit: usize,
    skip: usize,
) -> String {
    format!(
        "SELECT task, task_rev, task_seq, {columns} FROM event WHERE {} \
         AND verb IN ['{}'] ORDER BY task, task_rev, task_seq LIMIT {limit} START {skip}",
        range.holds("task"),
        verbs.join("', '")
    )
}

/// Gives `each` every event of the tasks of `range` whose verb is one of `verbs`: its `task`,
/// `task_rev` and `task_seq`, and `columns`. They are read in the order of `event_task`, each page
/// from the last one's last task on, past its rows already read, as the export reads notes. So a
/// task may have more of them than an answer holds.
pub(super) async fn events_in(
    sql: &Sql,
    range: Range<'_>,
    columns: &str,
    verbs: &[&str],
    mut each: impl FnMut(&Value),
) -> Result<(), VerifyError> {
    let mut from = range.first.to_owned();
    let mut skip = 0;
    let mut limit = EVENTS;
    loop {
        let rest = Range {
            first: &from,
            last: range.last,
        };
        let page = rows(sql, &mut limit, columns, |columns, limit| {
            events_query(rest, columns, verbs, limit, skip)
        })
        .await?;
        page.iter().for_each(&mut each);
        let Some(last) = page.last().filter(|_| page.len() == limit) else {
            return Ok(());
        };
        let last = text(last, "task")?;
        let tail = page.iter().rev();
        let tail = tail.take_while(|row| text(row, "task").is_ok_and(|task| task == last));
        let tail = tail.count();
        if last == from {
            skip += tail;
        } else {
            last.clone_into(&mut from);
            skip = tail;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_page_starts_after_the_last_record_read() {
        let mut pages = Pages::new("task", "rev", 10);
        assert_eq!(
            pages.query(&pages.columns, 10),
            "SELECT id, rev FROM task:.. LIMIT 10"
        );
        pages.after = Some("task:['uwb', 7]".to_owned());
        assert_eq!(
            pages.with("rev > 1").query("id", 5),
            "SELECT id FROM task:['uwb', 7]>.. WHERE rev > 1 LIMIT 5"
        );
    }

    #[test]
    fn a_range_is_from_a_pages_first_record_to_its_last() {
        let page = [1, 2, 9].map(|n| json!({"id": format!("task:['uwb', {n}]")}));
        assert_eq!(
            Range::of(&page).unwrap().holds("out"),
            "out >= task:['uwb', 1] AND out <= task:['uwb', 9]"
        );
        assert!(Range::of(&[]).is_err());
        assert!(Range::of(&[json!({"id": 7})]).is_err());
    }
}
