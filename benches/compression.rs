use std::{
    env, fs,
    hint::black_box,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use slimgate::{
    compress::{CompressionStats, Compressor},
    config::{Compression, Protocol},
};
use tempfile::tempdir;

#[derive(Deserialize)]
struct CorpusEntry {
    file: String,
}

struct Sample {
    name: String,
    request: Value,
}

fn read_samples(dir: &Path) -> anyhow::Result<Vec<Sample>> {
    let entries: Vec<CorpusEntry> = serde_json::from_slice(&fs::read(dir.join("manifest.json"))?)?;
    entries
        .into_iter()
        .map(|entry| {
            let content = fs::read_to_string(dir.join(&entry.file))?;
            let request = json!({
                "model": "benchmark-model",
                "messages": [{
                    "role": "tool", "tool_call_id": entry.file, "content": content
                }]
            });
            Ok(Sample {
                name: entry.file,
                request,
            })
        })
        .collect()
}

fn benchmark(criterion: &mut Criterion) {
    let dir = env::var_os("SLIMGATE_BENCH_CORPUS").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/slimgate-log-corpus"),
        PathBuf::from,
    );
    let samples = match read_samples(&dir) {
        Ok(samples) if !samples.is_empty() => samples,
        Ok(_) | Err(_) => {
            eprintln!("Capture the benchmark inputs with python benches/collect_logs.py");
            return;
        }
    };
    let settings = Compression::default();
    let directory = tempdir().expect("create temporary compression data directory");
    let warm = Compressor::new(directory.path());
    let bytes = report(&samples, &warm, &settings);

    let mut corpus = Sha256::new();
    for sample in &samples {
        corpus.update(sample.request.to_string());
    }
    let fingerprint = format!("{:x}", corpus.finalize());
    let mut group =
        criterion.benchmark_group(format!("developer log corpus {}", &fingerprint[..12]));
    group.throughput(Throughput::Bytes(bytes));
    group.bench_function("cold", |bench| {
        bench.iter_batched(
            || {
                let data = tempdir().expect("create temporary compression data directory");
                let pipeline = Compressor::new(data.path());
                let requests: Vec<_> = samples
                    .iter()
                    .map(|sample| sample.request.clone())
                    .collect();
                (data, pipeline, requests)
            },
            |(data, pipeline, mut requests)| {
                for request in &mut requests {
                    black_box(pipeline.compress(request, Protocol::OpenAi, &settings));
                }
                (data, pipeline, requests)
            },
            BatchSize::PerIteration,
        );
    });
    group.bench_function("warm", |bench| {
        bench.iter_batched(
            || {
                samples
                    .iter()
                    .map(|sample| sample.request.clone())
                    .collect::<Vec<_>>()
            },
            |mut requests| {
                for request in &mut requests {
                    black_box(warm.compress(request, Protocol::OpenAi, &settings));
                }
                requests
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn report(samples: &[Sample], pipeline: &Compressor, settings: &Compression) -> u64 {
    let mut totals = CompressionStats::default();
    let mut cold_times = Vec::new();
    let mut warm_times = Vec::new();
    println!(
        "{:<36} {:>10} {:>10} {:>9} {:>9}",
        "Sample", "Before B", "After B", "Cold ms", "Warm ms"
    );
    for sample in samples {
        let mut cold = sample.request.clone();
        let start = Instant::now();
        let stats = pipeline.compress(&mut cold, Protocol::OpenAi, settings);
        let cold_time = start.elapsed();

        let mut warm = sample.request.clone();
        let start = Instant::now();
        pipeline.compress(&mut warm, Protocol::OpenAi, settings);
        let warm_time = start.elapsed();
        assert_eq!(cold, warm, "stable output for {}", sample.name);

        totals.original_bytes += stats.original_bytes;
        totals.compressed_bytes += stats.compressed_bytes;
        cold_times.push(cold_time);
        warm_times.push(warm_time);
        println!(
            "{:<36} {:>10} {:>10} {:>9.3} {:>9.3}",
            sample.name,
            stats.original_bytes,
            stats.compressed_bytes,
            milliseconds(cold_time),
            milliseconds(warm_time)
        );
    }
    let percent = (totals.original_bytes - totals.compressed_bytes) as f64
        / totals.original_bytes.max(1) as f64
        * 100.0;
    println!(
        "{} samples, {} → {} tool-output bytes ({percent:.2}% saved)",
        samples.len(),
        totals.original_bytes,
        totals.compressed_bytes,
    );
    println!(
        "Compression-only latency p95 {:.3} ms cold, {:.3} ms warm",
        milliseconds(p95(&mut cold_times)),
        milliseconds(p95(&mut warm_times)),
    );
    totals.original_bytes
}

fn p95(times: &mut [Duration]) -> Duration {
    times.sort_unstable();
    let rank = (95 * times.len()).div_ceil(100);
    times[rank - 1]
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

criterion_group! {
    name = compression;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets = benchmark
}
criterion_main!(compression);
