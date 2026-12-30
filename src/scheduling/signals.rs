//! Pending input and active turns live only for the lifetime of this controller.
use super::{Dispatch, Store};
use crate::{agent::Steering, engine::tracker::Issue, git::Message};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub fn order(i: &Issue, resume: bool) -> (u32, bool, String, String) {
    (
        if i.priority == 0 {
            u32::MAX
        } else {
            i.priority
        },
        !resume,
        i.created.clone(),
        i.id.clone(),
    )
}

#[derive(Default)]
pub(crate) struct Signals {
    pub pending: HashMap<String, Wake>,
    pub active: HashMap<String, CancellationToken>,
    pub steering: HashMap<String, mpsc::Sender<Steering>>,
    pub stopped: HashSet<String>,
}

// Coalesce changes during an issue delivery. Comment bodies
// come from Linear at the turn boundary.
pub(crate) struct Wake {
    pub task: Dispatch,
    order: (u32, bool, String, String),
    reconcile: bool,
    pub requeue: bool,
    pub session_created: bool,
    pub comments: HashSet<(Option<String>, String, String)>,
    pub github: Vec<Message>,
}

pub(crate) struct Active<'a> {
    signals: &'a Mutex<Signals>,
    task: &'a Dispatch,
    pub wake: Option<Wake>,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        // A cancelled or panicking handler must also release its issue and unconsumed input.
        self.signals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .finish(self.task, self.wake.take());
    }
}

impl Signals {
    pub fn pending(&mut self, issue: &Issue, known: bool) -> &mut Wake {
        self.pending.entry(issue.id.clone()).or_insert_with(|| {
            info!(issue = %issue.identifier, issue_id = %issue.id, "Issue queued for delivery");
            Wake {
                task: Dispatch::new(issue.id.clone()),
                order: order(issue, known),
                reconcile: false,
                requeue: false,
                session_created: false,
                comments: HashSet::new(),
                github: Vec::new(),
            }
        })
    }

    pub fn wake(&mut self, issue: &Issue, known: bool) -> &mut Wake {
        let wake = self.pending(issue, known);
        wake.task.refresh();
        wake.reconcile = true;
        wake
    }

    pub fn interrupt(&self, issue: &str) {
        if let Some(turn) = self.active.get(issue) {
            turn.cancel();
        }
    }

    pub fn start<'a>(signals: &'a Mutex<Self>, task: &'a Dispatch) -> Option<Active<'a>> {
        let mut state = signals.lock().unwrap();
        let std::collections::hash_map::Entry::Vacant(active) =
            state.active.entry(task.issue.clone())
        else {
            return None;
        };
        active.insert(CancellationToken::new());
        Some(Active {
            signals,
            task,
            wake: None,
        })
    }

    fn finish(&mut self, task: &Dispatch, wake: Option<Wake>) {
        self.active.remove(&task.issue);
        self.steering.remove(&task.issue);
        let Some(mut wake) = wake else { return };

        // Restored input shares the retry budget of the delivery that consumed it.
        wake.task = task.clone();
        if let Some(pending) = self.pending.get_mut(&wake.task.issue) {
            let mut seen: HashSet<_> = wake.github.iter().map(|m| m.id.clone()).collect();
            pending.github.retain(|m| seen.insert(m.id.clone()));
            if !pending.reconcile
                && pending.github.is_empty()
                && pending.comments.is_subset(&wake.comments)
                && !pending.session_created
            {
                pending.task = wake.task;
            }
            pending.reconcile |= wake.reconcile;
            pending.requeue |= wake.requeue;
            pending.comments.extend(wake.comments);
            pending.github.splice(..0, wake.github);
            pending.session_created |= wake.session_created;
        } else {
            self.pending.insert(wake.task.issue.clone(), wake);
        }
    }
}

impl Store {
    pub(crate) async fn schedule(
        &self,
        signals: &Mutex<Signals>,
        maintenance: Option<impl Iterator<Item = Issue>>,
        retries: u32,
    ) -> Result<()> {
        let reconcile = maintenance.is_some();
        let mut due = HashMap::new();
        for issue in maintenance.into_iter().flatten() {
            due.insert(
                issue.id.clone(),
                (order(&issue, true), Dispatch::new(issue.id)),
            );
        }
        if due.is_empty() && signals.lock().unwrap().pending.is_empty()
            || self.cooldown("control").await?.is_some()
        {
            return Ok(());
        }
        self.enqueue(
            || {
                let signals = signals.lock().unwrap();
                due.extend(
                    signals
                        .pending
                        .iter()
                        .filter(|(id, _)| !signals.active.contains_key(*id))
                        .map(|(id, wake)| (id.clone(), (wake.order.clone(), wake.task.clone()))),
                );
                drop(signals);
                let mut due: Vec<_> = due.into_values().collect();
                due.sort_by(|(rank, _), (other, _)| rank.cmp(other));
                due.into_iter().map(|(_, task)| task).collect()
            },
            retries as usize + 1,
            reconcile,
        )
        .await
    }
}
