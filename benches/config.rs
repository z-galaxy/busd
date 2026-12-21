//! What busd costs to parse a configuration file, from its text in memory to the `Config` that it
//! gives, through `Config::parse`, on files typical of a system (`tests/data/typical`):
//!
//! - `parse/system.conf`: the configuration of the system bus: what the bus listens on, where its
//!   services are, and its default policy.
//! - `parse/Tasks1.conf`: the policy of a service as large as the largest of a system, the largest
//!   of the files: 438 lines, with 105 rules.
//!
//! Neither reads anything else: `Config::parse` leaves includes out, and neither has the
//! `<standard_session_servicedirs/>` that reads the environment.

use std::hint::black_box;

use busd::config::Config;
use criterion::{criterion_group, criterion_main, Criterion};

criterion_group!(benches, parse);
criterion_main!(benches);

fn parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse");
    for (id, text) in FILES {
        group.bench_function(id, |b| b.iter(|| Config::parse(black_box(text)).unwrap()));
    }
    group.finish();
}

/// The files that the benchmarks parse, by their ids.
const FILES: [(&str, &str); 2] = [
    (
        "system.conf",
        include_str!("../tests/data/typical/system.conf"),
    ),
    (
        "Tasks1.conf",
        include_str!("../tests/data/typical/system.d/org.example.Tasks1.conf"),
    ),
];
