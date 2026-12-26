//! Benchmark vector retrieval against a COPY of embeddings.db, without
//! importing entries or running the learned matcher. Query IDs: one per line.
use std::collections::HashSet;
use std::io::Write;
use std::time::Instant;

use musiclib_rs::pipeline::embedding::{EmbeddingCache, EmbeddingKnn};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(
        args.len() == 4,
        "usage: benchmark_vector_search <embedding-db-copy> <query-ids> <output.bin>"
    );
    tracing_subscriber::fmt()
        .with_env_filter(
            "musiclib_rs::pipeline::embedding=info,musiclib_rs::pipeline::embedding_gpu=info",
        )
        .with_writer(std::io::stderr)
        .init();
    let queries: Vec<i64> = std::fs::read_to_string(&args[2])?
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let focus: HashSet<i64> = queries.iter().copied().collect();
    let start = Instant::now();
    let cache = EmbeddingCache::open(&args[1], 256)?;
    let index = EmbeddingKnn::build_focused(&cache, &focus, &HashSet::from(["track"]), 20)?;
    let seconds = start.elapsed().as_secs_f64();
    let mut output = std::io::BufWriter::new(std::fs::File::create(&args[3])?);
    let mut total = 0;
    for query in &queries {
        let neighbors = index.knn(*query, 20, "track");
        output.write_all(&query.to_le_bytes())?;
        output.write_all(&(neighbors.len() as u32).to_le_bytes())?;
        for (id, distance) in &neighbors {
            output.write_all(&id.to_le_bytes())?;
            output.write_all(&distance.to_le_bytes())?;
        }
        total += neighbors.len();
    }
    output.flush()?;
    println!(
        "{}",
        serde_json::json!({"queries":queries.len(), "neighbors":total, "seconds":seconds})
    );
    Ok(())
}
