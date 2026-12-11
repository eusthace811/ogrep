//! A refresh receipt is never replaced with a local scan or a readiness flag.
use std::io::Read;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

/// What one `ogrep refresh` asks of the server beyond a full pass.
pub struct Request {
    pub paths_from: Option<PathBuf>,
    pub generation: Option<u64>,
    pub save: bool,
    pub evict_from: Option<PathBuf>,
}

/// Leaves room for the envelope under the server's 1 MiB request limit.
const MAX_BATCH_BYTES: usize = 768 * 1024;

pub fn run(
    root: &Path,
    index_path: Option<&Path>,
    timeout: Duration,
    request: &Request,
    json: bool,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let root = std::fs::canonicalize(root).context("cannot resolve refresh root")?;
    ensure!(root.is_dir(), "refresh root must be a directory");
    let root_text = root
        .to_str()
        .context("refresh requires a UTF-8 repository root")?;
    let paths = request.paths_from.as_deref().map(read_paths).transpose()?;
    let evict = request
        .evict_from
        .as_deref()
        .map(read_paths)
        .transpose()?
        .unwrap_or_default();
    let index = index_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ogrep_core::builder::default_index_dir(&root));
    let info = crate::serve::ServerInfo::load(&index)
        .context("refresh requires a running server; start ogrep serve for this root")?;
    let mut stream = info
        .connect(Some(remaining(deadline)?.min(Duration::from_secs(2))))
        .context("refresh server is unavailable; no freshness receipt was obtained")?;
    // Every batch but the last carries only paths; the last one applies the
    // generation, so it is acknowledged only once all of its paths are in.
    let batches: Vec<Option<&[String]>> = match &paths {
        None => vec![None],
        Some(paths) => batches(paths).into_iter().map(Some).collect(),
    };
    let mut result = serde_json::Value::Null;
    for (number, batch) in batches.iter().enumerate() {
        let last = number + 1 == batches.len();
        let mut params = serde_json::json!({
            "root": root_text,
            "timeout_ms": remaining(deadline)?.as_millis().max(1),
        });
        if let Some(batch) = batch {
            params["paths"] = serde_json::json!(batch);
        }
        if last {
            if let Some(generation) = request.generation {
                params["generation"] = generation.into();
            }
            if request.save {
                params["save"] = true.into();
            }
            if !evict.is_empty() {
                params["evict"] = serde_json::json!(evict);
            }
        }
        result = call(&mut stream, deadline, params)?;
        ensure!(
            result["status"] == "refreshed" && result["root"] == root_text,
            "server did not return a refresh receipt for this root"
        );
    }
    ensure!(
        result["elapsed_ms"].as_u64().is_some() && result["num_files"].as_u64().is_some(),
        "invalid refresh receipt"
    );
    if let Some(generation) = request.generation {
        ensure!(
            result["generation"] == generation && result["applied_generation"].as_u64().is_some(),
            "server did not acknowledge generation {generation}; upgrade ogrep serve"
        );
    }
    if json {
        println!("{result}");
    } else {
        let scope = match &paths {
            Some(paths) => format!("{} paths", paths.len()),
            None => "full pass".into(),
        };
        print!(
            "Refreshed {} ({scope}, {} content files, {} ms",
            root.display(),
            result["num_files"],
            result["elapsed_ms"]
        );
        if let Some(generation) = request.generation {
            print!(
                ", generation {generation}, saved generation {}",
                result["saved_generation"]
            );
        }
        println!(")");
    }
    Ok(())
}

/// One root-relative path per line; blank lines are skipped.
fn read_paths(file: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("cannot read path list {}", file.display()))?;
    Ok(text
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// An empty list is one empty batch: the request still carries the generation.
fn batches(paths: &[String]) -> Vec<&[String]> {
    let mut batches = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (end, path) in paths.iter().enumerate() {
        // Quotes, a comma, and room for JSON escapes.
        let size = path.len() * 2 + 3;
        if end > start && bytes + size > MAX_BATCH_BYTES {
            batches.push(&paths[start..end]);
            (start, bytes) = (end, 0);
        }
        bytes += size;
    }
    batches.push(&paths[start..]);
    batches
}

fn call(
    stream: &mut TcpStream,
    deadline: Instant,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    let request =
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "refresh", "params": params});
    crate::serve::write_line(stream, request.to_string())
        .context("could not send refresh request")?;
    let mut response = read_response(stream, deadline)?;
    if let Some(error) = response.get("error") {
        bail!(
            "refresh failed ({}): {}; no freshness receipt was obtained",
            error["code"],
            error["message"].as_str().unwrap_or("invalid server error")
        );
    }
    ensure!(
        response["jsonrpc"] == "2.0" && response["id"] == 1,
        "invalid refresh response envelope"
    );
    Ok(response["result"].take())
}

fn remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(
        !remaining.is_zero(),
        "refresh wait timed out; server work may continue; retry before relying on indexed freshness"
    );
    Ok(remaining)
}

fn read_response(stream: &mut TcpStream, deadline: Instant) -> Result<serde_json::Value> {
    const MAX_RECEIPT_BYTES: usize = 64 * 1024;
    let mut response = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        // Reset to the remaining total budget on each read, so a trickling
        // peer cannot extend the client deadline with periodic partial data.
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let read = stream.read(&mut buffer)
            .context("refresh response unavailable or timed out; server work may continue; no freshness receipt was obtained")?;
        ensure!(read != 0, "server disconnected before the refresh receipt");
        let end = buffer[..read].iter().position(|byte| *byte == b'\n');
        response.extend_from_slice(&buffer[..end.unwrap_or(read)]);
        ensure!(
            response.len() <= MAX_RECEIPT_BYTES,
            "refresh response exceeded 64 KiB"
        );
        remaining(deadline)?;
        if end.is_some() {
            return serde_json::from_slice(&response).context("invalid refresh response JSON");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_keep_order_stay_under_the_request_limit_and_never_vanish() {
        assert_eq!(batches(&[]), vec![&[] as &[String]]);
        let paths: Vec<String> = (0..40_000).map(|n| format!("dir/{n:020}.json")).collect();
        let split = batches(&paths);
        assert!(split.len() > 1);
        assert_eq!(split.concat(), paths);
        for batch in split {
            let request = serde_json::json!({"paths": batch}).to_string();
            assert!(request.len() <= MAX_BATCH_BYTES, "{}", request.len());
        }
    }
}
