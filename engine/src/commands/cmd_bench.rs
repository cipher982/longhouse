//! Bench command — benchmark file parsing and compression.

use std::path::PathBuf;

use crate::pipeline::compressor::CompressionAlgo;

#[allow(clippy::too_many_arguments)]
pub fn cmd_bench(
    level: &str,
    compress: bool,
    parallel: bool,
    workers: usize,
    algo: CompressionAlgo,
    ship_url: Option<&str>,
    ship_token: Option<&str>,
    ship_machine_id: Option<&str>,
    ship_concurrency: usize,
    mixed_live_count: usize,
    mixed_live_max_p95_ms: f64,
    synthetic_files: usize,
    synthetic_events_per_file: usize,
    synthetic_bytes_per_event: usize,
) -> anyhow::Result<()> {
    let synthetic_holder = if synthetic_files > 0 {
        eprintln!(
            "Generating {} synthetic Claude JSONL file(s) with {} event(s)/file...",
            synthetic_files, synthetic_events_per_file
        );
        Some(crate::bench::generate_synthetic_claude_files(
            synthetic_files,
            synthetic_events_per_file,
            synthetic_bytes_per_event,
        )?)
    } else {
        None
    };

    let all_files = if let Some(generated) = synthetic_holder.as_ref() {
        generated.files.clone()
    } else {
        eprintln!("Discovering session files...");
        crate::bench::discover_session_files()
    };
    eprintln!("Found {} non-empty JSONL files", all_files.len());

    let total_bytes: u64 = all_files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    eprintln!(
        "Total: {:.2} GB on disk",
        total_bytes as f64 / 1_073_741_824.0
    );

    let files: Vec<PathBuf> = match level.to_uppercase().as_str() {
        "L1" => all_files.into_iter().take(1).collect(),
        "L2" => {
            let count = all_files.len().div_ceil(10);
            all_files.into_iter().take(count).collect()
        }
        "L3" => all_files,
        _ => {
            anyhow::bail!("Unknown level: {}. Use L1, L2, or L3", level);
        }
    };

    let sample_bytes: u64 = files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();

    let num_workers = if workers == 0 {
        crate::config::cpu_count()
    } else {
        workers
    };

    let mode_label = match (parallel, ship_url) {
        (_, Some(url)) if mixed_live_count > 0 => format!(
            "ship storage-v2 -> {} (archive concurrency {}, live probes {})",
            url, ship_concurrency, mixed_live_count
        ),
        (_, Some(url)) => format!(
            "ship storage-v2 -> {} (concurrency {})",
            url, ship_concurrency
        ),
        (true, None) => format!("parallel ({} workers)", num_workers),
        (false, None) => "sequential".to_string(),
    };

    eprintln!(
        "\n--- {} benchmark: {} files, {:.2} GB ---",
        level.to_uppercase(),
        files.len(),
        sample_bytes as f64 / 1_073_741_824.0
    );
    eprintln!(
        "Mode: {}, Compress: {}",
        mode_label,
        if compress { "yes" } else { "parse-only" }
    );

    if let Some(url) = ship_url {
        let token = ship_token
            .ok_or_else(|| anyhow::anyhow!("--ship-token is required when --ship-url is set"))?;
        let machine_id = ship_machine_id.ok_or_else(|| {
            anyhow::anyhow!("--ship-machine-id is required when --ship-url is set")
        })?;
        let result = crate::bench::run_benchmark_ship(
            &files,
            url,
            token,
            machine_id,
            ship_concurrency,
            mixed_live_count,
            algo,
        )?;
        result.print_summary(mixed_live_max_p95_ms);
        if !result.archive_succeeded() {
            anyhow::bail!(
                "storage-v2 ship bench failed: repair envelopes did not all receive valid receipts"
            );
        }
        if mixed_live_count > 0 && !result.live_sla_passes(mixed_live_max_p95_ms) {
            anyhow::bail!(
                "mixed live/archive bench failed: live p95 or failures exceeded threshold"
            );
        }
    } else if parallel {
        let result = crate::bench::run_benchmark_parallel_with(&files, compress, num_workers, algo);
        result.print_summary();
    } else {
        let result = crate::bench::run_benchmark_with(&files, compress, algo);
        result.print_summary();
    }

    Ok(())
}
