use crate::generate::{assemble, request_for};
use crate::hash::{freshness, hash_content, hash_dir, hash_map, Freshness};
use crate::llm::{DescribeRequest, DescribeResponse, Llm};
use crate::map::{render, DirMap};
use crate::parse::{extract, Symbol};
use crate::walk::{walk, SourceDir};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunStats {
    pub generated: usize,
    pub skipped_unchanged: usize,
    /// Directories that got no usable description, so no new map, in this run.
    pub failed: Vec<String>,
}

fn read_dir_contents(dir: &Path, files: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for name in files {
        // Lossy, so that one Latin-1 comment does not drop the file from both
        // the symbol table and the staleness check.
        if let Ok(bytes) = fs::read(dir.join(name)) {
            out.insert(name.clone(), String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    out
}

/// Batch API ids must match `^[a-zA-Z0-9_-]{1,64}$`. Directory paths often do
/// not (`.github`, `[slug]`, non-ASCII, deep nesting), so those are cleaned up,
/// shortened, and kept unique with a hash of the full path.
fn custom_id_for(rel_path: &str) -> String {
    if rel_path.is_empty() {
        return "root".to_string();
    }
    let legal = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if rel_path != "root" && rel_path.len() <= 64 && rel_path.chars().all(legal) {
        return rel_path.to_string();
    }
    let clean: String = rel_path
        .chars()
        .map(|c| if legal(c) { c } else { '_' })
        .take(47)
        .collect();
    format!("{clean}_{}", hash_content(rel_path))
}

fn child_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn depth(rel_path: &str) -> usize {
    if rel_path.is_empty() {
        0
    } else {
        rel_path.matches('/').count() + 1
    }
}

/// A directory waiting for its description.
struct Pending<'a> {
    dir: &'a SourceDir,
    request: DescribeRequest,
    symbols: Vec<Symbol>,
    hashes: BTreeMap<String, String>,
    subdir_hashes: BTreeMap<String, String>,
}

pub fn run(
    root: &Path,
    out_dir: &Path,
    derived_from: &str,
    llm: &dyn Llm,
    existing: &BTreeMap<String, DirMap>,
) -> Result<(BTreeMap<String, DirMap>, RunStats)> {
    // walk() returns deepest-first, so a directory's children are always
    // finished before the directory itself is described. Directories at the same
    // depth do not depend on each other and can be described together.
    let dirs = walk(root)?;
    let mut finished: BTreeMap<String, DirMap> = BTreeMap::new();
    let mut stats = RunStats::default();

    for level in dirs.chunk_by(|a, b| depth(&a.rel_path) == depth(&b.rel_path)) {
        let mut stale: Vec<Pending> = Vec::new();

        for dir in level {
            let contents = read_dir_contents(&root.join(&dir.rel_path), &dir.files);
            let hashes = hash_dir(&contents);

            // Parents summarize children's maps, never children's source. A
            // child that failed this run is still described by its old map.
            let children: Vec<(&String, &DirMap)> = dir
                .subdirs
                .iter()
                .filter_map(|name| {
                    let path = child_path(&dir.rel_path, name);
                    let map = finished.get(&path).or_else(|| existing.get(&path))?;
                    Some((name, map))
                })
                .collect();
            let subdir_hashes: BTreeMap<String, String> = children
                .iter()
                .map(|(name, map)| (name.to_string(), hash_map(map)))
                .collect();

            // Content-hash short-circuit: an unchanged directory with unchanged
            // children keeps its map and costs nothing. This is what makes
            // incremental runs nearly free. Everything it needs is in the map
            // file, so it also holds after a run that failed or was cut short.
            if let Some(prev) = existing.get(&dir.rel_path) {
                if freshness(prev, &hashes) == Freshness::Fresh
                    && prev.subdir_hashes == subdir_hashes
                {
                    finished.insert(dir.rel_path.clone(), prev.clone());
                    stats.skipped_unchanged += 1;
                    continue;
                }
            }

            let mut symbols = Vec::new();
            for (name, text) in &contents {
                symbols.extend(extract(name, text));
            }
            let child_summaries: Vec<(String, String)> = children
                .iter()
                .map(|(name, map)| (name.to_string(), map.what.clone()))
                .collect();
            let request = request_for(
                &custom_id_for(&dir.rel_path),
                &dir.rel_path,
                &symbols,
                &dir.files,
                &child_summaries,
            );
            stale.push(Pending {
                dir,
                request,
                symbols,
                hashes,
                subdir_hashes,
            });
        }

        for group in stale.chunks(llm.max_requests().max(1)) {
            let requests = group.iter().map(|p| p.request.clone()).collect();
            let mut responses: BTreeMap<String, DescribeResponse> = llm
                .describe(requests)?
                .into_iter()
                .map(|r| (r.custom_id.clone(), r))
                .collect();

            for pending in group {
                let rel_path = &pending.dir.rel_path;
                let Some(mut response) = responses.remove(&pending.request.custom_id) else {
                    // Fail closed: no usable response means no new map for this
                    // directory. An earlier one stays, and stays stale.
                    stats.failed.push(rel_path.clone());
                    continue;
                };
                // Like symbols, subdirectories are only written out if they exist.
                for (name, _) in &mut response.subdir_notes {
                    *name = name
                        .trim_start_matches("./")
                        .trim_end_matches('/')
                        .to_string();
                }
                response
                    .subdir_notes
                    .retain(|(name, _)| pending.dir.subdirs.contains(name));

                let map = DirMap {
                    hashes: pending.hashes.clone(),
                    subdir_hashes: pending.subdir_hashes.clone(),
                    ..assemble(
                        rel_path,
                        derived_from,
                        &pending.symbols,
                        &BTreeMap::new(),
                        &response,
                    )
                };

                let dest = out_dir.join(rel_path);
                fs::create_dir_all(&dest)?;
                fs::write(dest.join("_map.md"), render(&map))?;

                finished.insert(rel_path.clone(), map);
                stats.generated += 1;
            }
        }
    }

    // Delete the maps of directories that are gone. The paths come from map
    // files, so refuse any that could leave `out_dir`. An empty walk is more
    // likely a wrong root than a repository with no code.
    if !dirs.is_empty() {
        let live: BTreeSet<&str> = dirs.iter().map(|d| d.rel_path.as_str()).collect();
        for path in existing.keys().filter(|p| !live.contains(p.as_str())) {
            let inside = Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_)));
            if inside && !path.is_empty() {
                let _ = fs::remove_file(out_dir.join(path).join("_map.md"));
            }
        }
    }

    Ok((finished, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::fake::FakeLlm;
    use std::collections::HashMap;

    fn fixture() -> &'static Path {
        Path::new("tests/fixtures/demo")
    }

    /// A fake that answers every request with a generic description, so the
    /// orchestration itself is what's under test.
    struct EchoLlm;
    impl Llm for EchoLlm {
        fn describe(
            &self,
            reqs: Vec<crate::llm::DescribeRequest>,
        ) -> Result<Vec<DescribeResponse>> {
            Ok(reqs
                .iter()
                .map(|r| DescribeResponse {
                    custom_id: r.custom_id.clone(),
                    what: format!("Directory {}.", r.dir_path),
                    entry_symbol: r.symbol_names.first().cloned(),
                    key_symbols: r
                        .symbol_names
                        .iter()
                        .map(|n| (n.clone(), format!("{n} does things")))
                        .collect(),
                    look_here_for: vec![r.dir_path.clone()],
                    subdir_notes: r
                        .child_summaries
                        .iter()
                        .map(|(n, s)| (n.clone(), s.clone()))
                        .collect(),
                })
                .collect())
        }
    }

    /// Copy the fixture into a writable tempdir so a test can mutate a source file.
    fn copy_fixture(dest: &Path) {
        for entry in ignore::WalkBuilder::new(fixture())
            .hidden(false)
            .build()
            .flatten()
        {
            let rel = entry.path().strip_prefix(fixture()).unwrap();
            let target = dest.join(rel);
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                std::fs::create_dir_all(&target).unwrap();
            } else if entry.file_type().is_some_and(|t| t.is_file()) {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }

    #[test]
    fn generates_a_map_for_every_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (maps, stats) =
            run(fixture(), tmp.path(), "abc123", &EchoLlm, &BTreeMap::new()).unwrap();

        assert!(maps.contains_key("src/settlement"));
        assert!(maps.contains_key("src"));
        assert!(maps.contains_key(""));
        assert_eq!(stats.generated, maps.len());
    }

    #[test]
    fn parents_receive_child_summaries() {
        let tmp = tempfile::tempdir().unwrap();
        let (maps, _) = run(fixture(), tmp.path(), "abc123", &EchoLlm, &BTreeMap::new()).unwrap();

        let src = &maps["src"];
        let names: Vec<&str> = src.subdirs.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"settlement"), "got {names:?}");
        assert!(names.contains(&"chain"), "got {names:?}");
    }

    #[test]
    fn every_generated_map_passes_anchor_validation() {
        use crate::anchor::validate;

        let tmp = tempfile::tempdir().unwrap();
        let (maps, _) = run(fixture(), tmp.path(), "abc123", &EchoLlm, &BTreeMap::new()).unwrap();

        for (rel, m) in &maps {
            let dir = fixture().join(rel);
            let mut symbols = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    if e.path().is_file() {
                        let name = e.file_name().to_string_lossy().to_string();
                        if let Ok(src) = std::fs::read_to_string(e.path()) {
                            symbols.extend(extract(&name, &src));
                        }
                    }
                }
            }
            assert_eq!(validate(m, &symbols), vec![], "anchors broken in {rel}");
        }
    }

    #[test]
    fn unchanged_directories_are_skipped_on_a_second_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (first, _) = run(fixture(), tmp.path(), "abc123", &EchoLlm, &BTreeMap::new()).unwrap();
        let (_, stats) = run(fixture(), tmp.path(), "abc123", &EchoLlm, &first).unwrap();

        assert_eq!(
            stats.generated, 0,
            "nothing changed, so nothing regenerates"
        );
        assert_eq!(stats.skipped_unchanged, first.len());
    }

    #[test]
    fn incremental_regeneration_converges_with_full_regeneration() {
        let repo = tempfile::tempdir().unwrap();
        copy_fixture(repo.path());

        let out_a = tempfile::tempdir().unwrap();
        let (before, _) = run(
            repo.path(),
            out_a.path(),
            "sha1",
            &EchoLlm,
            &BTreeMap::new(),
        )
        .unwrap();

        // Change one file in one directory.
        std::fs::write(
            repo.path().join("src/settlement/batcher.rs"),
            "pub struct Batch {\n    pub items: Vec<u64>,\n}\n\npub fn submit_batch() {}\n\npub fn retry_batch() {}\n",
        )
        .unwrap();

        // Incremental: reuse the stale maps as `existing`.
        let out_inc = tempfile::tempdir().unwrap();
        let (incremental, stats) =
            run(repo.path(), out_inc.path(), "sha2", &EchoLlm, &before).unwrap();

        // Full: no prior maps at all.
        let out_full = tempfile::tempdir().unwrap();
        let (full, _) = run(
            repo.path(),
            out_full.path(),
            "sha2",
            &EchoLlm,
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(
            incremental["src/settlement"], full["src/settlement"],
            "incremental and full generation must agree on a touched directory"
        );
        assert!(
            stats.skipped_unchanged > 0,
            "untouched directories must be skipped, not regenerated"
        );
    }

    /// Counts how many directories are actually sent to the model, which is the
    /// cost driver. A one-file change must not trigger a full-repo rebuild.
    struct CountingLlm {
        calls: std::cell::RefCell<usize>,
    }
    impl Llm for CountingLlm {
        fn describe(
            &self,
            reqs: Vec<crate::llm::DescribeRequest>,
        ) -> Result<Vec<DescribeResponse>> {
            *self.calls.borrow_mut() += reqs.len();
            EchoLlm.describe(reqs)
        }
    }

    #[test]
    fn a_one_file_change_regenerates_only_the_touched_directory_and_its_ancestors() {
        let repo = tempfile::tempdir().unwrap();
        copy_fixture(repo.path());

        let out = tempfile::tempdir().unwrap();
        let (before, _) = run(repo.path(), out.path(), "sha1", &EchoLlm, &BTreeMap::new()).unwrap();

        std::fs::write(
            repo.path().join("src/settlement/batcher.rs"),
            "pub fn only_this_changed() {}\n",
        )
        .unwrap();

        let counting = CountingLlm {
            calls: std::cell::RefCell::new(0),
        };
        let out2 = tempfile::tempdir().unwrap();
        run(repo.path(), out2.path(), "sha2", &counting, &before).unwrap();

        // src/settlement changed, so src and the root must be re-rolled-up to
        // pick up its new summary. src/chain is untouched and must be skipped.
        assert_eq!(
            *counting.calls.borrow(),
            3,
            "expected src/settlement + src + root, and NOT src/chain"
        );
    }

    #[test]
    fn writes_map_files_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        run(fixture(), tmp.path(), "abc123", &EchoLlm, &BTreeMap::new()).unwrap();
        assert!(tmp.path().join("src/settlement/_map.md").exists());
        assert!(tmp.path().join("_map.md").exists());
    }

    #[test]
    fn dropped_responses_are_counted_and_omit_the_directory() {
        let tmp = tempfile::tempdir().unwrap();
        // FakeLlm with no canned responses returns nothing for every request.
        let empty = FakeLlm {
            responses: HashMap::new(),
        };
        let (maps, stats) = run(fixture(), tmp.path(), "abc123", &empty, &BTreeMap::new()).unwrap();

        assert!(maps.is_empty(), "no responses means no maps");
        assert!(!stats.failed.is_empty());
        assert_eq!(stats.generated, 0);
    }
}
