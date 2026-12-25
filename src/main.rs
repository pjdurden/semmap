use anyhow::{Context, Result};
use clap::Parser;
use semmap::llm::http::{HttpLlm, API_BASE};
use semmap::map::parse as parse_map;
use semmap::orchestrate::run;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mapgen",
    about = "Generate navigation maps for a code repository"
)]
struct Args {
    /// Repository root to map
    #[arg(long, default_value = ".")]
    root: PathBuf,

    /// Directory to write the mirrored map tree into
    #[arg(long)]
    out: PathBuf,

    /// Commit SHA these maps are derived from
    #[arg(long)]
    derived_from: String,

    /// Model for directory descriptions
    #[arg(long, default_value = "claude-haiku-4-5")]
    model: String,

    /// Effort level. Leave unset for claude-haiku-4-5, which rejects it.
    #[arg(long)]
    effort: Option<String>,

    /// Use the Batch API (50% cheaper, minutes of latency instead of seconds)
    #[arg(long)]
    batch: bool,

    /// Send API requests, including the key, to this address instead
    #[arg(long, default_value = API_BASE)]
    api_base: String,
}

/// Load any maps already present in the output tree so unchanged directories
/// can be skipped instead of regenerated.
fn load_existing(out: &PathBuf) -> BTreeMap<String, semmap::map::DirMap> {
    let mut found = BTreeMap::new();
    // No ignore rules: generated maps are often git-ignored in the repository.
    let walker = ignore::WalkBuilder::new(out)
        .standard_filters(false)
        .build();
    for entry in walker.flatten() {
        if entry.file_name() != "_map.md" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Ok(map) = parse_map(&text) {
            found.insert(map.path.clone(), map);
        }
    }
    found
}

fn main() -> Result<ExitCode> {
    let args = Args::parse();
    let api_key = std::env::var("ANTHROPIC_API_KEY").context("ANTHROPIC_API_KEY is not set")?;

    let llm = HttpLlm {
        api_key,
        model: args.model.clone(),
        effort: args.effort.clone(),
        use_batch: args.batch,
        api_base: args.api_base.trim_end_matches('/').to_string(),
        poll_interval: std::time::Duration::from_secs(30),
    };

    let existing = load_existing(&args.out);
    let (maps, stats) = run(&args.root, &args.out, &args.derived_from, &llm, &existing)?;

    println!(
        "{} generated, {} unchanged, {} failed, {} maps total",
        stats.generated,
        stats.skipped_unchanged,
        stats.failed.len(),
        maps.len()
    );
    if stats.failed.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    // Every other map is written. Running again retries these, and refreshes
    // the parents that describe them.
    eprintln!(
        "error: {} directories have no new map this run:",
        stats.failed.len()
    );
    for dir in &stats.failed {
        eprintln!("  {}", if dir.is_empty() { "." } else { dir.as_str() });
    }
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Repositories commonly ignore generated files. Losing the previous maps to
    /// that would silently pay for a full regeneration on every run.
    #[test]
    fn existing_maps_are_found_even_when_git_ignores_them() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join(".git")).unwrap();
        std::fs::write(repo.path().join(".gitignore"), "_map.md\n").unwrap();
        let out = repo.path().join("maps");
        std::fs::create_dir_all(out.join("src")).unwrap();
        std::fs::write(out.join("src/_map.md"), "# src\nWhat: x\n").unwrap();
        assert!(load_existing(&out).contains_key("src"));
    }
}
