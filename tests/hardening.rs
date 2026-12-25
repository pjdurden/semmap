//! End-to-end behaviour on awkward repositories, driven through the public API
//! with a stand-in for the model.

use anyhow::Result;
use semmap::llm::{DescribeRequest, DescribeResponse, Llm};
use semmap::map::{parse, render, DirMap};
use semmap::orchestrate::{run, RunStats};
use semmap::parse::extract;
use semmap::walk::walk;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Answers with whatever `reply` makes of the request, and remembers requests.
struct Stub<F: Fn(&DescribeRequest) -> DescribeResponse> {
    reply: F,
    seen: RefCell<Vec<DescribeRequest>>,
}

impl<F: Fn(&DescribeRequest) -> DescribeResponse> Llm for Stub<F> {
    fn describe(&self, reqs: Vec<DescribeRequest>) -> Result<Vec<DescribeResponse>> {
        let out = reqs.iter().map(&self.reply).collect();
        self.seen.borrow_mut().extend(reqs);
        Ok(out)
    }
}

fn plain(r: &DescribeRequest) -> DescribeResponse {
    DescribeResponse {
        custom_id: r.custom_id.clone(),
        what: format!("Code in {}.", r.dir_path),
        key_symbols: r
            .symbol_names
            .iter()
            .map(|n| (n.clone(), "a symbol".to_string()))
            .collect(),
        subdir_notes: r.child_summaries.clone(),
        ..Default::default()
    }
}

fn stub<F: Fn(&DescribeRequest) -> DescribeResponse>(reply: F) -> Stub<F> {
    Stub {
        reply,
        seen: RefCell::new(Vec::new()),
    }
}

fn write(root: &Path, rel: &str, text: impl AsRef<[u8]>) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Read maps back from disk the way a later mapgen run does.
fn from_disk(out: &Path) -> BTreeMap<String, DirMap> {
    let mut found = BTreeMap::new();
    for entry in ignore::WalkBuilder::new(out).build().flatten() {
        if entry.file_name() == "_map.md" {
            let text = fs::read_to_string(entry.path()).unwrap();
            let map = parse(&text).unwrap_or_else(|e| panic!("{e:#} in\n{text}"));
            found.insert(map.path.clone(), map);
        }
    }
    found
}

/// Map a repository, then map it again unchanged from the files on disk.
fn second_run<F: Fn(&DescribeRequest) -> DescribeResponse>(root: &Path, reply: F) -> RunStats {
    let out = tempfile::tempdir().unwrap();
    let llm = stub(reply);
    run(root, out.path(), "sha1", &llm, &BTreeMap::new()).unwrap();
    let existing = from_disk(out.path());
    run(root, out.path(), "sha2", &llm, &existing).unwrap().1
}

fn assert_nothing_regenerates(stats: RunStats) {
    assert_eq!(stats.generated, 0, "{stats:?}");
    assert!(stats.skipped_unchanged > 0, "{stats:?}");
}

#[test]
fn root_map_is_reused_from_disk() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "main.py", "def main(): pass\n");
    assert_nothing_regenerates(second_run(repo.path(), plain));
}

#[test]
fn file_names_with_spaces_and_unicode_are_reused_from_disk() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "my tools/run it (copy).py", "def go(): pass\n");
    write(repo.path(), "日本語/設定.py", "def 読む(): pass\n");
    assert_nothing_regenerates(second_run(repo.path(), plain));
}

#[test]
fn multi_line_and_empty_model_text_still_makes_a_readable_map() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "main.py", "def main(): pass\n");
    assert_nothing_regenerates(second_run(repo.path(), |r| DescribeResponse {
        what: "First line.\n\n# not/the/path\nHashes:\n".into(),
        key_symbols: vec![("main".into(), "runs\nit".into())],
        look_here_for: vec!["one\ntwo".into()],
        ..plain(r)
    }));
    assert_nothing_regenerates(second_run(repo.path(), |r| DescribeResponse {
        what: String::new(),
        key_symbols: vec![("main".into(), String::new())],
        look_here_for: vec![String::new()],
        ..plain(r)
    }));
}

#[test]
fn removing_a_directory_refreshes_its_parent_and_removes_its_map() {
    let repo = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write(repo.path(), "app/main.py", "def main(): pass\n");
    write(repo.path(), "app/old/gone/x.py", "def x(): pass\n");
    write(repo.path(), "lib/util.py", "def util(): pass\n");
    let llm = stub(plain);
    run(repo.path(), out.path(), "sha1", &llm, &BTreeMap::new()).unwrap();
    assert!(out.path().join("app/old/gone/_map.md").exists());

    fs::remove_dir_all(repo.path().join("app/old")).unwrap();
    let existing = from_disk(out.path());
    let (maps, stats) = run(repo.path(), out.path(), "sha2", &llm, &existing).unwrap();

    assert!(maps["app"].subdirs.is_empty(), "{:?}", maps["app"].subdirs);
    assert!(!out.path().join("app/old/_map.md").exists());
    assert!(!out.path().join("app/old/gone/_map.md").exists());
    assert_eq!(stats.generated, 2, "app and the root, not lib: {stats:?}");
}

#[test]
fn a_map_file_cannot_point_deletion_outside_the_output_directory() {
    let repo = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let out = base.path().join("out");
    write(repo.path(), "main.py", "def main(): pass\n");
    write(base.path(), "victim/_map.md", "keep me");
    let hostile = BTreeMap::from([("../victim".to_string(), DirMap::default())]);
    run(repo.path(), &out, "sha1", &stub(plain), &hostile).unwrap();
    assert!(base.path().join("victim/_map.md").exists());
}

#[test]
fn a_file_that_is_not_utf8_is_still_tracked() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "latin.py", b"# caf\xe9\ndef old(): pass\n");
    let out = tempfile::tempdir().unwrap();
    let llm = stub(plain);
    let (first, _) = run(repo.path(), out.path(), "sha1", &llm, &BTreeMap::new()).unwrap();
    assert_eq!(first[""].key_symbols[0].0.name, "old");

    write(repo.path(), "latin.py", b"# caf\xe9\ndef new(): pass\n");
    let (second, _) = run(repo.path(), out.path(), "sha2", &llm, &first).unwrap();
    assert_eq!(second[""].key_symbols[0].0.name, "new");
}

#[test]
fn invented_subdirectories_are_dropped() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "real/a.py", "def a(): pass\n");
    let out = tempfile::tempdir().unwrap();
    let llm = stub(|r: &DescribeRequest| {
        let mut resp = plain(r);
        resp.subdir_notes = vec![
            ("./real/".into(), "exists".into()),
            ("imaginary".into(), "does not".into()),
        ];
        resp
    });
    let (maps, _) = run(repo.path(), out.path(), "sha", &llm, &BTreeMap::new()).unwrap();
    assert_eq!(
        maps[""].subdirs,
        [("real".to_string(), "exists".to_string())]
    );
    assert!(maps["real"].subdirs.is_empty());
}

/// The Batch API only accepts ids matching ^[a-zA-Z0-9_-]{1,64}$.
#[test]
fn custom_ids_are_accepted_by_the_batch_api() {
    let repo = tempfile::tempdir().unwrap();
    let deep = "packages/some-long-package-name/src/components/navigation/sidebar/items";
    for dir in [
        "app/[slug]/(group)",
        ".github/scripts",
        "日本語",
        "a b",
        deep,
    ] {
        write(repo.path(), &format!("{dir}/x.py"), "def x(): pass\n");
    }
    let out = tempfile::tempdir().unwrap();
    let llm = stub(plain);
    run(repo.path(), out.path(), "sha", &llm, &BTreeMap::new()).unwrap();

    let mut ids: Vec<String> = llm
        .seen
        .borrow()
        .iter()
        .map(|r| r.custom_id.clone())
        .collect();
    for id in &ids {
        let legal = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        assert!(
            (1..=64).contains(&id.len()) && id.chars().all(legal),
            "{id:?}"
        );
    }
    let total = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), total, "ids must be unique");
}

#[test]
fn grouped_go_types_are_anchored_to_their_own_line() {
    let src = "package p\n\ntype (\n\tA struct{}\n\tB interface{}\n)\n\ntype C struct{}\n";
    let lines: Vec<(String, usize)> = extract("p.go", src)
        .into_iter()
        .map(|s| (s.name, s.line))
        .collect();
    let want = [("A", 4), ("B", 5), ("C", 8)].map(|(n, l)| (n.to_string(), l));
    assert_eq!(lines, want);
}

#[cfg(unix)]
#[test]
fn an_unreadable_ignored_directory_does_not_stop_the_walk() {
    use std::os::unix::fs::PermissionsExt;
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "main.py", "def main(): pass\n");
    write(repo.path(), "node_modules/x/i.js", "function i() {}\n");
    let locked = repo.path().join("node_modules/x");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let result = walk(repo.path());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(result.unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn symlink_loops_and_empty_repositories_are_fine() {
    let repo = tempfile::tempdir().unwrap();
    assert!(walk(repo.path()).unwrap().is_empty());
    let out = tempfile::tempdir().unwrap();
    let (maps, stats) = run(repo.path(), out.path(), "s", &stub(plain), &BTreeMap::new()).unwrap();
    assert!(maps.is_empty() && stats == RunStats::default());

    write(repo.path(), "a/x.py", "def x(): pass\n");
    std::os::unix::fs::symlink("..", repo.path().join("a/loop")).unwrap();
    std::os::unix::fs::symlink("nowhere", repo.path().join("a/broken.py")).unwrap();
    assert_eq!(walk(repo.path()).unwrap().len(), 2);
}

/// A target directory can be the root itself, e.g. `--root ./build`.
#[test]
fn a_root_named_like_an_ignored_directory_is_still_mapped() {
    let repo = tempfile::tempdir().unwrap();
    write(repo.path(), "build/x.py", "def x(): pass\n");
    assert_eq!(walk(&repo.path().join("build")).unwrap().len(), 1);
}

#[test]
fn rendered_maps_parse_back_unchanged() {
    let original = DirMap {
        derived_from: "abc".into(),
        what: "Root.".into(),
        subdirs: vec![("(auth)".into(), "login".into()), ("b".into(), "x".into())],
        hashes: BTreeMap::from([("a b.py".to_string(), "1234".to_string())]),
        ..Default::default()
    };
    assert_eq!(parse(&render(&original)).unwrap(), original);
}

/// An empty walk is far more likely a mistyped `--root` than a repository that
/// lost all its code, so it must not wipe the maps.
#[test]
fn an_empty_root_does_not_delete_existing_maps() {
    let repo = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write(repo.path(), "a/x.py", "def x(): pass\n");
    let llm = stub(plain);
    let (maps, _) = run(repo.path(), out.path(), "s", &llm, &BTreeMap::new()).unwrap();
    run(empty.path(), out.path(), "s", &llm, &maps).unwrap();
    assert!(out.path().join("a/_map.md").exists());
}
