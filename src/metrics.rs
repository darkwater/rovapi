//! Prometheus metrics, served as text at `/metrics`.
//!
//! Counters that code updates as it goes (HTTP requests, schedule queries,
//! live connections) are process-wide statics; sizes of in-memory state and
//! of the process itself are read when scraped.

use std::{
    collections::BTreeMap,
    fmt::Write,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::Duration,
};

/// Upper bounds of the duration histograms, in seconds.
const BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// A monotonically increasing count.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn increment(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A value that goes up and down.
#[derive(Debug, Default)]
pub struct Gauge(AtomicI64);

impl Gauge {
    pub const fn new() -> Self {
        Self(AtomicI64::new(0))
    }

    pub fn add(&self, delta: i64) {
        self.0.fetch_add(delta, Ordering::Relaxed);
    }

    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// How long something took, in [`BUCKETS`].
#[derive(Debug, Default)]
pub struct Histogram {
    buckets: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    sum_micros: AtomicU64,
}

impl Histogram {
    pub const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKETS.len()],
            count: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, duration: Duration) {
        let seconds = duration.as_secs_f64();
        if let Some(bucket) = BUCKETS.iter().position(|bound| seconds <= *bound) {
            self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
    }

    fn write(&self, out: &mut Text, name: &str, labels: &[(&str, &str)]) {
        let mut cumulative = 0;
        for (bound, bucket) in BUCKETS.iter().zip(&self.buckets) {
            cumulative += bucket.load(Ordering::Relaxed);
            let le = bound.to_string();
            let mut with_bound = labels.to_vec();
            with_bound.push(("le", &le));
            out.sample(&format!("{name}_bucket"), &with_bound, cumulative);
        }
        let count = self.count.load(Ordering::Relaxed);
        let mut with_bound = labels.to_vec();
        with_bound.push(("le", "+Inf"));
        out.sample(&format!("{name}_bucket"), &with_bound, count);
        let sum = self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6;
        out.sample(&format!("{name}_sum"), labels, sum);
        out.sample(&format!("{name}_count"), labels, count);
    }
}

/// Histograms and counts keyed by a label value, created on first use.
#[derive(Debug, Default)]
pub struct Labelled<T: 'static> {
    entries: Mutex<BTreeMap<String, &'static T>>,
}

impl<T: Default + 'static> Labelled<T> {
    pub const fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    /// The entry for `label`. Entries live for the rest of the process, so
    /// labels must come from a small, fixed set.
    pub fn get(&self, label: &str) -> &'static T {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get(label) {
            return entry;
        }
        let entry: &'static T = Box::leak(Box::default());
        entries.insert(label.to_owned(), entry);
        entry
    }

    fn each(&self) -> Vec<(String, &'static T)> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .iter()
            .map(|(label, entry)| (label.clone(), *entry))
            .collect()
    }
}

/// HTTP requests by route and status.
pub static HTTP_REQUESTS: Labelled<Labelled<Counter>> = Labelled::new();
/// HTTP request durations by route.
pub static HTTP_DURATION: Labelled<Histogram> = Labelled::new();
/// Time spent waiting for a schedule connection.
pub static SCHEDULE_QUEUE: Histogram = Histogram::new();
/// Time schedule queries ran.
pub static SCHEDULE_QUERY: Histogram = Histogram::new();
/// Schedule queries by outcome: `ok`, `error`, `queue_timeout`, `timeout`.
pub static SCHEDULE_QUERIES: Labelled<Counter> = Labelled::new();
/// Realtime messages by source and dossier (`KV6posinfo`, ...), with
/// `failed` for those that could not be parsed.
pub static REALTIME_MESSAGES: Labelled<Labelled<Counter>> = Labelled::new();
/// KV6 reports by data owner and what became of them: `position` (taken,
/// with a position), `no_position`, `no_vehicle`, or ignored as older than
/// what was already known of the journey (`older_than_journey`) or the
/// vehicle (`older_than_vehicle`); `malformed` records were skipped.
pub static KV6_REPORTS: Labelled<Labelled<Counter>> = Labelled::new();
/// Vehicles' movements by how their trail got them: `followed` their trip's
/// shape, went from or to a place `off_shape`, or had `no_shape` to follow
/// (yet). `new_run` is the first position on a trip.
pub static TRAIL_STEPS: Labelled<Counter> = Labelled::new();
/// Open `/vehicles/live` connections.
pub static LIVE_CONNECTIONS: Gauge = Gauge::new();
/// Snapshots sent before their vehicles' routes were all looked up.
pub static LIVE_EARLY_SNAPSHOTS: Counter = Counter::new();

/// Metrics text under construction.
pub struct Text {
    out: String,
}

impl Text {
    pub fn new() -> Self {
        Self { out: String::new() }
    }

    /// Starts a metric family.
    pub fn family(&mut self, name: &str, kind: &str, help: &str) -> &mut Self {
        let _ = writeln!(self.out, "# HELP {name} {help}");
        let _ = writeln!(self.out, "# TYPE {name} {kind}");
        self
    }

    pub fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl ToString) {
        self.out.push_str(name);
        if !labels.is_empty() {
            self.out.push('{');
            for (index, (key, label)) in labels.iter().enumerate() {
                if index > 0 {
                    self.out.push(',');
                }
                let escaped = label
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n");
                let _ = write!(self.out, "{key}=\"{escaped}\"");
            }
            self.out.push('}');
        }
        let _ = writeln!(self.out, " {}", value.to_string());
    }

    /// A family with one unlabelled sample.
    pub fn single(&mut self, name: &str, kind: &str, help: &str, value: impl ToString) {
        self.family(name, kind, help).sample(name, &[], value);
    }

    pub fn finish(self) -> String {
        self.out
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}

/// Writes the metrics the statics above hold.
pub fn write_recorded(out: &mut Text) {
    out.family(
        "rovapi_http_requests_total",
        "counter",
        "HTTP requests by route and status.",
    );
    for (route, statuses) in HTTP_REQUESTS.each() {
        for (status, counter) in statuses.each() {
            out.sample(
                "rovapi_http_requests_total",
                &[("route", &route), ("status", &status)],
                counter.get(),
            );
        }
    }
    out.family(
        "rovapi_http_request_duration_seconds",
        "histogram",
        "HTTP request durations by route.",
    );
    for (route, histogram) in HTTP_DURATION.each() {
        histogram.write(
            out,
            "rovapi_http_request_duration_seconds",
            &[("route", &route)],
        );
    }

    out.family(
        "rovapi_schedule_queries_total",
        "counter",
        "Schedule database queries by outcome.",
    );
    for (outcome, counter) in SCHEDULE_QUERIES.each() {
        out.sample(
            "rovapi_schedule_queries_total",
            &[("outcome", &outcome)],
            counter.get(),
        );
    }
    out.family(
        "rovapi_realtime_dossier_messages_total",
        "counter",
        "Realtime messages per source and dossier; `failed` could not be parsed.",
    );
    for (source, dossiers) in REALTIME_MESSAGES.each() {
        for (dossier, counter) in dossiers.each() {
            out.sample(
                "rovapi_realtime_dossier_messages_total",
                &[("source", &source), ("dossier", &dossier)],
                counter.get(),
            );
        }
    }
    out.family(
        "rovapi_realtime_kv6_reports_total",
        "counter",
        "KV6 reports per data owner, by what became of them.",
    );
    for (owner, outcomes) in KV6_REPORTS.each() {
        for (outcome, counter) in outcomes.each() {
            out.sample(
                "rovapi_realtime_kv6_reports_total",
                &[("data_owner", &owner), ("outcome", &outcome)],
                counter.get(),
            );
        }
    }
    out.family(
        "rovapi_realtime_trail_steps_total",
        "counter",
        "Vehicle movements, by whether their trail follows the trip's shape.",
    );
    for (outcome, counter) in TRAIL_STEPS.each() {
        out.sample(
            "rovapi_realtime_trail_steps_total",
            &[("outcome", &outcome)],
            counter.get(),
        );
    }
    out.family(
        "rovapi_schedule_queue_seconds",
        "histogram",
        "Time spent waiting for a schedule database connection.",
    );
    SCHEDULE_QUEUE.write(out, "rovapi_schedule_queue_seconds", &[]);
    out.family(
        "rovapi_schedule_query_seconds",
        "histogram",
        "Time schedule database queries ran.",
    );
    SCHEDULE_QUERY.write(out, "rovapi_schedule_query_seconds", &[]);

    out.single(
        "rovapi_live_connections",
        "gauge",
        "Open live vehicle connections.",
        LIVE_CONNECTIONS.get(),
    );
    out.single(
        "rovapi_live_early_snapshots_total",
        "counter",
        "Live snapshots sent before all their routes were looked up.",
        LIVE_EARLY_SNAPSHOTS.get(),
    );
}

/// Writes the process's memory, CPU time and threads, from `/proc`.
pub fn write_process(out: &mut Text) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return;
    };
    let kilobytes = |key: &str| {
        status.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix(':')?;
            value.trim().trim_end_matches(" kB").parse::<u64>().ok()
        })
    };
    for (key, name, help) in [
        (
            "VmRSS",
            "process_resident_memory_bytes",
            "Resident memory size.",
        ),
        (
            "VmSize",
            "process_virtual_memory_bytes",
            "Virtual memory size.",
        ),
        (
            "RssAnon",
            "rovapi_process_anonymous_memory_bytes",
            "Resident memory not backed by files: the heap.",
        ),
        ("VmSwap", "rovapi_process_swap_bytes", "Memory swapped out."),
    ] {
        if let Some(value) = kilobytes(key) {
            out.single(name, "gauge", help, value * 1024);
        }
    }
    if let Some(threads) = kilobytes("Threads") {
        out.single("rovapi_process_threads", "gauge", "Threads.", threads);
    }
    write_allocator(out);
    // utime and stime, fields 14 and 15, in clock ticks of (nearly always)
    // a hundredth of a second; after the command name, which may hold spaces.
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat")
        && let Some((_, rest)) = stat.rsplit_once(')')
    {
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let ticks = |index: usize| fields.get(index)?.parse::<u64>().ok();
        if let (Some(user), Some(system)) = (ticks(11), ticks(12)) {
            out.single(
                "process_cpu_seconds_total",
                "counter",
                "User and system CPU time.",
                (user + system) as f64 / 100.0,
            );
        }
    }
}

/// Writes what the allocator holds: the bytes the program has allocated, and
/// the pages it keeps resident for them. The difference is fragmentation and
/// freed memory not yet returned to the system.
#[cfg(not(target_env = "msvc"))]
fn write_allocator(out: &mut Text) {
    use tikv_jemalloc_ctl::{epoch, stats};
    // The statistics are a snapshot taken when the epoch advances.
    if epoch::advance().is_err() {
        return;
    }
    if let Ok(allocated) = stats::allocated::read() {
        out.single(
            "rovapi_allocator_allocated_bytes",
            "gauge",
            "Heap memory the program has allocated and not freed.",
            allocated,
        );
    }
    if let Ok(resident) = stats::resident::read() {
        out.single(
            "rovapi_allocator_resident_bytes",
            "gauge",
            "Memory the allocator keeps resident, including freed pages not yet returned.",
            resident,
        );
    }
}

#[cfg(target_env = "msvc")]
fn write_allocator(_out: &mut Text) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histograms_are_cumulative_with_a_sum() {
        let histogram = Histogram::new();
        histogram.observe(Duration::from_millis(3));
        histogram.observe(Duration::from_millis(30));
        histogram.observe(Duration::from_secs(60));
        let mut text = Text::new();
        histogram.write(&mut text, "t", &[("route", "/a")]);
        let text = text.finish();
        assert!(text.contains("t_bucket{route=\"/a\",le=\"0.001\"} 0\n"));
        assert!(text.contains("t_bucket{route=\"/a\",le=\"0.005\"} 1\n"));
        assert!(text.contains("t_bucket{route=\"/a\",le=\"0.05\"} 2\n"));
        assert!(text.contains("t_bucket{route=\"/a\",le=\"10\"} 2\n"));
        assert!(text.contains("t_bucket{route=\"/a\",le=\"+Inf\"} 3\n"));
        assert!(text.contains("t_sum{route=\"/a\"} 60.033\n"));
        assert!(text.contains("t_count{route=\"/a\"} 3\n"));
    }

    #[test]
    fn labels_are_escaped() {
        let mut text = Text::new();
        text.sample("m", &[("source", "a\"b\\c")], 1);
        assert_eq!(text.finish(), "m{source=\"a\\\"b\\\\c\"} 1\n");
    }
}
