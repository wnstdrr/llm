//! How much the model has to read, in bytes instead of time.

mod common;

use std::thread;
use std::time::Duration;

use criterion::measurement::{Measurement, ValueFormatter};
use criterion::{Criterion, SamplingMode, Throughput, criterion_group, criterion_main};

/// Lets criterion compare sizes like times.
struct Bytes;

impl Measurement for Bytes {
    type Intermediate = ();
    type Value = u64;

    fn start(&self) {}
    fn end(&self, (): ()) -> u64 {
        unreachable!("sizes are passed to iter_custom")
    }
    fn add(&self, a: &u64, b: &u64) -> u64 {
        a + b
    }
    fn zero(&self) -> u64 {
        0
    }
    fn to_f64(&self, value: &u64) -> f64 {
        *value as f64
    }
    fn formatter(&self) -> &dyn ValueFormatter {
        &Bytes
    }
}

impl ValueFormatter for Bytes {
    fn scale_values(&self, _: f64, _: &mut [f64]) -> &'static str {
        "bytes"
    }
    fn scale_throughputs(&self, _: f64, _: &Throughput, _: &mut [f64]) -> &'static str {
        "bytes"
    }
    fn scale_for_machines(&self, _: &mut [f64]) -> &'static str {
        "bytes"
    }
}

fn sizes(c: &mut Criterion<Bytes>) {
    let mut group = c.benchmark_group("context");
    group.sampling_mode(SamplingMode::Flat);
    for size in common::SIZES {
        // Always the same, so measure once.
        let mut bytes = None;
        group.bench_function(size.name, |b| {
            let bytes = *bytes.get_or_insert_with(|| (size.measure)() as u64);
            b.iter_custom(|iterations| {
                // Criterion doubles the iterations until some time has passed,
                // which would overflow without any.
                thread::sleep(Duration::from_millis(2));
                bytes * iterations
            });
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .with_measurement(Bytes)
        .sample_size(10)
        .noise_threshold(0.0)
        .warm_up_time(Duration::from_millis(1))
        .measurement_time(Duration::from_millis(50));
    targets = sizes
}
criterion_main!(benches);
