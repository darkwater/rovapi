//! Provides the shapes of the trips vehicles are on to the realtime state,
//! so that their trails can follow them.
//!
//! A shape is read from the schedule once, when the first vehicle starts on
//! a trip with it; usually at the first stop, before it drives. When another
//! schedule is activated, those in use are read again from that.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Weak},
};

use jiff::Timestamp;

use super::state::{LiveRun, RealtimeState};
use crate::{
    AppState,
    geo::Line,
    gtfs::service_day,
    storage::{SqliteReader, StorageError},
};

/// Runs looked up per query.
const BATCH: usize = 200;

/// The shapes in use of one schedule, by their row ID in it.
#[derive(Default)]
struct Loaded {
    schedule: PathBuf,
    shapes: HashMap<i64, Weak<Line>>,
}

/// Provides `realtime` with shapes from the active schedule of `state`
/// until the process ends.
pub async fn provide(state: AppState, realtime: Arc<RealtimeState>) {
    let mut wanted = realtime.wanted_shapes();
    let mut loaded = Loaded::default();
    let mut runs = Vec::new();
    while wanted.recv_many(&mut runs, BATCH).await > 0 {
        let mut batch = std::mem::take(&mut runs);
        // Without a schedule, the state asks again in a while.
        let Ok(schedule) = state.schedule() else {
            continue;
        };
        if loaded.schedule != schedule.path() {
            loaded = Loaded::from(&schedule);
            batch.extend(realtime.runs_with_shapes());
        }
        for batch in batch.chunks(BATCH) {
            match loaded.load(&schedule, batch).await {
                Ok(shapes) => realtime.set_shapes(shapes),
                Err(error) => tracing::warn!(%error, "could not load the shapes of live vehicles"),
            }
        }
    }
}

impl Loaded {
    fn from(schedule: &SqliteReader) -> Self {
        Self {
            schedule: schedule.path().to_owned(),
            shapes: HashMap::new(),
        }
    }

    async fn load(
        &mut self,
        schedule: &SqliteReader,
        runs: &[LiveRun],
    ) -> Result<Vec<(LiveRun, Arc<Line>)>, StorageError> {
        self.shapes.retain(|_, shape| shape.strong_count() > 0);

        let running = service_day::dates_running_at(Timestamp::now(), schedule.timezone());
        let runs: Vec<_> = runs
            .iter()
            .map(|run| {
                let keys = run.schedule_keys(running);
                (run.clone(), keys)
            })
            .collect();
        let keys: Vec<_> = runs.iter().flat_map(|(_, keys)| keys).cloned().collect();
        let ids = schedule
            .run(move |store| store.shapes_by_realtime_id(&keys))
            .await?;

        // Held here until they are handed over, or they would be gone.
        let mut shapes: HashMap<i64, Arc<Line>> = HashMap::new();
        let mut missing = Vec::new();
        for &id in ids.values() {
            match self.shapes.get(&id).and_then(Weak::upgrade) {
                Some(shape) => {
                    shapes.insert(id, shape);
                }
                None => missing.push(id),
            }
        }
        missing.sort_unstable();
        missing.dedup();
        let lines = schedule
            .run(move |store| {
                let mut lines = Vec::with_capacity(missing.len());
                for id in missing {
                    if let Some(line) = Line::new(&store.shape_line(id)?) {
                        lines.push((id, Arc::new(line)));
                    }
                }
                Ok(lines)
            })
            .await?;
        for (id, line) in lines {
            self.shapes.insert(id, Arc::downgrade(&line));
            shapes.insert(id, line);
        }

        Ok(runs
            .into_iter()
            .filter_map(|(run, keys)| {
                let id = keys.iter().find_map(|key| ids.get(key))?;
                Some((run, Arc::clone(shapes.get(id)?)))
            })
            .collect())
    }
}
