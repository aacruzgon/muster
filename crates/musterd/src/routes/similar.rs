//! The tasks a title looks like (docs/duplicate-tasks.md): what a create names in its answer,
//! and `GET /v1/search?similar=true`. The search index picks the candidates and weighs the
//! words, the store reads the candidates, and `muster-core` has the rule.

use std::collections::BTreeSet;
use std::sync::Arc;

use muster_api::SimilarTaskView;
use muster_core::{
    ExitCode, ProjectKey, SIMILAR_CANDIDATES, SIMILAR_NAMED, SearchField, SearchText, TaskId,
    is_audit, similar_titles,
};
use muster_search::{IndexError, SearchIndex};
use muster_store::{NewTask, SearchHit, Store, TaskHead, survivors};

use super::tasks::search_error;
use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::search_index::NotReady;

/// The tasks to name in the answer to a create of `new`: up to [`SIMILAR_NAMED`], the most similar
/// first. None for an audit, or for a title no search takes (only stopwords, or more than its 64
/// words).
///
/// It never fails a create, nor holds one up past [`crate::search_index::LOOKUP`]: when the index
/// is building, busy, absent or too slow, there are none, and `muster_similar_lookups_total` counts
/// the reason. It takes no turn of the searches' or pages': it holds the titles of a few tasks.
pub(super) async fn at_create<S: Store + 'static>(
    state: &AppState<S>,
    new: &NewTask,
) -> Vec<SimilarTaskView> {
    if is_audit(&new.labels, false) {
        return Vec::new();
    }
    let Ok(title) = SearchText::new(new.title.as_str()) else {
        return Vec::new();
    };
    let lookup = async {
        let index = state.search().fresh().await.map_err(|e| skipped(&e))?;
        similar_tasks(state.store(), index, new.project.clone(), title)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e.problem().detail(), "can't look for similar tasks");
                "failed"
            })
    };
    let looked = tokio::time::timeout(state.search().lookup(), lookup)
        .await
        .unwrap_or(Err("slow"));
    state.metrics().similar_lookup(match &looked {
        Ok(found) if found.is_empty() => "none",
        Ok(_) => "found",
        Err(why) => why,
    });
    let mut found = looked.unwrap_or_default();
    found.truncate(SIMILAR_NAMED);
    found
        .into_iter()
        .map(|task| SimilarTaskView {
            id: task.id,
            title: task.title,
            status: task.status.into(),
            outcome: task.outcome.map(Into::into),
        })
        .collect()
}

/// Why a lookup was skipped, as its metric says it.
fn skipped(why: &NotReady) -> &'static str {
    match why {
        NotReady::Off => "off",
        NotReady::Building => "building",
        NotReady::Behind => "busy",
        NotReady::Failed(_) => "failed",
    }
}

/// The tasks of `project` whose title is similar to `title` ([`similar_titles`]), the most
/// similar first and then by id, audits left out. One that was closed as a duplicate is replaced
/// by the task its edges lead to ([`survivors`]), named once, at its best place, and left out if
/// they lead to none. At most [`SIMILAR_CANDIDATES`].
///
/// # Errors
/// When the index or the store can't be read.
pub(super) async fn similar_tasks<S: Store>(
    store: &S,
    index: Arc<SearchIndex>,
    project: ProjectKey,
    title: SearchText,
) -> ApiResult<Vec<TaskHead>> {
    let candidates: Vec<TaskId> = {
        let (index, title) = (Arc::clone(&index), title.clone());
        in_index(move || index.title_candidates(&project, &title, SIMILAR_CANDIDATES)).await?
    };
    let mut tasks = store.task_heads(&candidates).await.map_err(search_error)?;
    tasks.retain(|task| !task.is_audit());
    let ranked = in_index(move || ranked(&index, &title, tasks)).await?;

    let duplicates: Vec<TaskId> = ranked
        .iter()
        .filter(|task| task.is_closed_duplicate())
        .map(|task| task.id.clone())
        .collect();
    let survivors = survivors(store, &duplicates).await.map_err(search_error)?;
    let mut named = BTreeSet::new();
    Ok(ranked
        .into_iter()
        .filter_map(|task| {
            if task.is_closed_duplicate() {
                survivors.get(&task.id).cloned()
            } else {
                Some(task)
            }
        })
        .filter(|task| named.insert(task.id.clone()))
        .collect())
}

/// Those of `tasks` whose title is similar to `title`, the most similar first and then by id.
fn ranked(
    index: &SearchIndex,
    title: &SearchText,
    tasks: Vec<TaskHead>,
) -> Result<Vec<TaskHead>, IndexError> {
    let titles: Vec<&str> = core::iter::once(title.as_str())
        .chain(tasks.iter().map(|task| task.title.as_str()))
        .collect();
    let weighed = index.weigh(&titles)?;
    let Some((new, old)) = weighed.split_first() else {
        return Ok(Vec::new());
    };
    let mut similar: Vec<(f64, TaskHead)> = old
        .iter()
        .zip(tasks)
        .filter_map(|(old, task)| Some((similar_titles(new, old)?, task)))
        .collect();
    similar.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    Ok(similar.into_iter().map(|(_, task)| task).collect())
}

/// The first `limit` of the tasks found, as a search's hits: each matched in its title.
pub(super) fn hits(found: Vec<TaskHead>, limit: usize) -> Vec<SearchHit> {
    found
        .into_iter()
        .take(limit)
        .map(|task| SearchHit {
            task: task.id,
            matched: [SearchField::Title].into(),
        })
        .collect()
}

/// Reads the index on tokio's blocking threads.
///
/// # Errors
/// Unreachable when the index can't be read.
pub(super) async fn in_index<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, IndexError> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|e| ApiError::internal(format!("the search index's search failed: {e}")))?
        .map_err(|e| {
            ApiError::new(
                ExitCode::Unreachable,
                format!("the search index can't be read: {e}"),
            )
        })
}
