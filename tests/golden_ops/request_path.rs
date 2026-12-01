use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration as StdDuration;

use elysiandb::configuration::Config;
use elysiandb::globals;
use elysiandb::gocompat::json::{self, Value};
use elysiandb::gocompat::time::Duration;
use elysiandb::metrics::{self, Moment, Sources};
use elysiandb::sync::MutexGuard;

use super::log_state;

struct Setup {
    _state: MutexGuard<'static, ()>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        metrics::reset();
    }
}

fn setup(sources: Sources, _edit: impl FnOnce(&mut Config)) -> Setup {
    let state = log_state();
    globals::set_config(Some(Arc::new(Config::default())));
    metrics::reset();
    metrics::set_sources(sources);
    Setup { _state: state }
}

struct SeriesJson {
    series: BTreeMap<String, Vec<Option<f64>>>,
}

fn series(range_name: &str, since: i64) -> SeriesJson {
    let (s, ok) = metrics::series(range_name, since);
    assert!(ok, "unknown range {range_name:?}");
    let data = json::marshal(&s).unwrap_or_else(|e| panic!("marshal: {e}"));
    let out = json::unmarshal_value(&data).unwrap_or_else(|e| panic!("unmarshal: {e}"));
    let mut parsed = SeriesJson {
        series: BTreeMap::new(),
    };
    for (name, values) in out
        .get("series")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let list = values
            .as_array()
            .map(|a| a.iter().map(Value::as_f64).collect())
            .unwrap_or_default();
        parsed.series.insert(name.clone(), list);
    }
    parsed
}

fn last(s: &SeriesJson, name: &str) -> Option<f64> {
    let Some(values) = s.series.get(name) else {
        panic!("missing series {name:?}");
    };
    let Some(v) = values.last() else {
        panic!("series {name:?} is empty");
    };
    *v
}

fn source<T: 'static>(f: impl Fn() -> T + Send + Sync + 'static) -> metrics::Source<T> {
    Some(Arc::new(f))
}

fn millis(n: u64) -> StdDuration {
    StdDuration::from_millis(n)
}

const REQUEST_PATH_SERIES: [&str; 22] = [
    "http_read_ms",
    "http_read_p95_ms",
    "http_worker_wait_ms",
    "http_worker_wait_p95_ms",
    "http_slot_wait_ms",
    "http_slot_wait_p95_ms",
    "http_handler_ms",
    "http_handler_p95_ms",
    "http_write_ms",
    "http_write_p95_ms",
    "http_conns_waiting",
    "http_conns_queued",
    "http_conns_serving",
    "http_conns_writing",
    "http_accepted_rps",
    "worker_queued",
    "worker_reserved_queued",
    "worker_busy",
    "sched_delay_p95_ms",
    "sched_delay_max_ms",
    "http_accept_cpu_cores",
    "http_poller_cpu_cores",
];

fn path_times(read: u64, wait: u64, slot: u64, handler: u64, write: u64) -> metrics::PathTimes {
    metrics::PathTimes {
        read: millis(read),
        worker_wait: millis(wait),
        slot_wait: millis(slot),
        handler: millis(handler),
        write: millis(write),
    }
}

#[test]
fn request_path_series_are_listed_after_the_existing_ones() {
    let names = metrics::series_names();
    if names.len() != 122 {
        panic!("expected 122 series, got {}", names.len());
    }
    if names[98] != "startup_ms" {
        panic!(
            "the existing series must keep their place, got {:?}",
            names[98]
        );
    }
    if names[99..121] != REQUEST_PATH_SERIES {
        panic!("unexpected new series: {:?}", &names[99..121]);
    }
    if names[121] != "checkpoints_stopped" {
        panic!("unexpected last series: {:?}", names[121]);
    }
}

#[test]
fn request_path_series_follow_the_observed_requests() {
    let accepted = Arc::new(AtomicI64::new(10));
    let read = accepted.clone();
    let _s = setup(
        Sources {
            http_path: source(move || metrics::HttpPathSample {
                conns_waiting: 4,
                conns_queued: 3,
                conns_serving: 2,
                conns_writing: 1,
                accepted: read.load(Ordering::SeqCst) as u64,
                worker_queued: 5,
                worker_reserved_queued: 6,
                worker_busy: 7,
                accept_thread: None,
                poller_thread: None,
            }),
            ..Sources::default()
        },
        |_| {},
    );
    let t0 = Moment::now();

    metrics::tick(t0.clone());
    metrics::observe_http_path(&path_times(2, 4, 6, 8, 10));
    metrics::observe_http_path(&path_times(4, 8, 12, 16, 20));
    accepted.store(30, Ordering::SeqCst);
    metrics::tick(t0.add(Duration::SECOND));

    let s = series("15m", 0);
    let checks = [
        ("http_read_ms", 3.0),
        ("http_worker_wait_ms", 6.0),
        ("http_slot_wait_ms", 9.0),
        ("http_handler_ms", 12.0),
        ("http_write_ms", 15.0),
        ("http_conns_waiting", 4.0),
        ("http_conns_queued", 3.0),
        ("http_conns_serving", 2.0),
        ("http_conns_writing", 1.0),
        ("http_accepted_rps", 20.0),
        ("worker_queued", 5.0),
        ("worker_reserved_queued", 6.0),
        ("worker_busy", 7.0),
    ];
    for (name, want) in checks {
        let got = last(&s, name);
        if got != Some(want) {
            panic!("{name} = {got:?}, want {want}");
        }
    }

    for name in [
        "http_read_p95_ms",
        "http_worker_wait_p95_ms",
        "http_slot_wait_p95_ms",
        "http_handler_p95_ms",
        "http_write_p95_ms",
    ] {
        if !last(&s, name).is_some_and(|v| v > 0.0) {
            panic!("{name} must be a positive number, got {:?}", last(&s, name));
        }
    }

    for name in [
        "sched_delay_p95_ms",
        "sched_delay_max_ms",
        "http_accept_cpu_cores",
        "http_poller_cpu_cores",
    ] {
        if last(&s, name).is_some() {
            panic!("{name} must be null without a probe or a thread");
        }
    }

    metrics::tick(t0.add(Duration::SECOND * 2));
    let s = series("15m", 0);
    for name in ["http_read_ms", "http_read_p95_ms", "http_write_ms"] {
        if last(&s, name).is_some() {
            panic!("{name} must be null when no request was served");
        }
    }
    if last(&s, "http_accepted_rps") != Some(0.0) {
        panic!("no connection accepted in the last second");
    }
}

#[test]
fn request_path_series_are_null_without_their_source() {
    let _s = setup(Sources::default(), |_| {});
    let t0 = Moment::now();

    metrics::tick(t0.clone());
    metrics::tick(t0.add(Duration::SECOND));

    let s = series("15m", 0);
    for name in REQUEST_PATH_SERIES {
        if last(&s, name).is_some() {
            panic!("{name} must be null, got {:?}", last(&s, name));
        }
    }
}

#[test]
fn thread_cpu_series_are_always_present_as_a_number_or_null() {
    let tid = metrics::current_thread_id();
    let _s = setup(
        Sources {
            http_path: source(move || metrics::HttpPathSample {
                accept_thread: tid,
                poller_thread: Some(u64::MAX),
                ..metrics::HttpPathSample::default()
            }),
            ..Sources::default()
        },
        |_| {},
    );
    let t0 = Moment::now();

    metrics::tick(t0.clone());
    metrics::tick(t0.add(Duration::SECOND));

    let (raw, _) = metrics::series("15m", 0);
    let body = String::from_utf8(raw.marshal_json()).expect("UTF-8");
    for name in ["http_accept_cpu_cores", "http_poller_cpu_cores"] {
        let key = format!("\"{name}\":[");
        let Some(at) = body.find(&key) else {
            panic!("{name} is missing from the series");
        };
        let rest = &body[at + key.len()..];
        let value = &rest[..rest.find(']').expect("end of the series")];
        if value != "null" && value.parse::<f64>().is_err() {
            panic!("{name} must be a number or null, got {value:?}");
        }
    }

    let s = series("15m", 0);
    let accept = last(&s, "http_accept_cpu_cores");
    if cfg!(target_os = "linux") {
        if !accept.is_some_and(|v| v >= 0.0) {
            panic!("http_accept_cpu_cores must be measured on Linux, got {accept:?}");
        }
    } else if accept.is_some() {
        panic!("http_accept_cpu_cores must be null where threads cannot be measured");
    }
    if last(&s, "http_poller_cpu_cores").is_some() {
        panic!("an unknown thread must give null");
    }
}

#[test]
fn sched_probe_publishes_a_delay() {
    let _s = setup(Sources::default(), |_| {});

    metrics::start();
    let deadline = std::time::Instant::now() + StdDuration::from_secs(10);
    while metrics::path::SCHED_DELAY.snapshot().total() < 2 {
        if std::time::Instant::now() >= deadline {
            panic!("the probe never woke up");
        }
        std::thread::yield_now();
    }
    metrics::stop();
    metrics::tick(Moment::now().add(Duration::SECOND * 10));

    for range in ["15m", "1h"] {
        let s = series(range, 0);
        for name in ["sched_delay_p95_ms", "sched_delay_max_ms"] {
            let values = s.series.get(name).expect("series");
            if !values.iter().flatten().any(|v| *v >= 0.0) {
                panic!("{range}: {name} has no value: {values:?}");
            }
        }
    }
}

#[test]
fn path_p95_is_zero_when_a_step_takes_no_time() {
    let _s = setup(Sources::default(), |_| {});
    let t0 = Moment::now();

    metrics::tick(t0.clone());
    metrics::observe_http_path(&path_times(2, 4, 0, 8, 10));
    metrics::observe_http_path(&path_times(4, 8, 0, 16, 20));
    metrics::tick(t0.add(Duration::SECOND));

    let s = series("15m", 0);
    assert_eq!(last(&s, "http_slot_wait_ms"), Some(0.0));
    assert_eq!(last(&s, "http_slot_wait_p95_ms"), Some(0.0));
    assert!(last(&s, "http_handler_p95_ms").is_some_and(|v| v > 0.0));
}

#[test]
fn sched_p95_never_exceeds_the_max_of_its_step() {
    let _s = setup(Sources::default(), |_| {});
    let t0 = Moment::now();

    metrics::tick(t0.clone());
    metrics::path::observe_sched_delay(StdDuration::from_micros(1200));
    metrics::tick(t0.add(Duration::SECOND));

    let s = series("15m", 0);
    assert_eq!(last(&s, "sched_delay_max_ms"), Some(1.2));
    assert_eq!(last(&s, "sched_delay_p95_ms"), Some(1.2));

    metrics::tick(t0.add(Duration::SECOND * 10));
    let s = series("1h", 0);
    assert_eq!(last(&s, "sched_delay_max_ms"), Some(1.2));
    assert_eq!(last(&s, "sched_delay_p95_ms"), Some(1.2));
}
