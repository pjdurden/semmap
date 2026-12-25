//! Drives mapgen against a fake API on localhost. Nothing here leaves the
//! machine and no key is needed.

use semmap::llm::http::HttpLlm;
use semmap::map::{parse, DirMap};
use semmap::orchestrate::run;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Good,
    NoText,
    /// Batch only: a result of this type instead of `succeeded`.
    Unsuccessful(&'static str),
    /// Batch only: no line for this entry at all.
    Missing,
}

#[derive(Default)]
struct State {
    /// Directories that do not get a good reply.
    bad: BTreeMap<String, Reply>,
    /// Prompts in the order they arrived, by directory.
    asked: Vec<(String, String)>,
    batches: Vec<Vec<(String, String)>>,
    polls: usize,
    /// Polls that answer `in_progress` before the batch ends.
    pending_polls: usize,
    /// GET requests that answer 529 before the server recovers.
    overloaded: usize,
    unauthorized: bool,
}

struct FakeApi {
    base: String,
    state: Arc<Mutex<State>>,
}

fn directory_of(prompt: &str) -> String {
    let line = prompt.lines().find_map(|l| l.strip_prefix("Directory: "));
    line.unwrap().to_string()
}

fn message(dir: &str, reply: Reply) -> Value {
    if reply == Reply::NoText {
        return json!({"content": [], "stop_reason": "refusal"});
    }
    let text = json!({
        "what": format!("About <{dir}>."), "entry_symbol": null,
        "key_symbols": [], "look_here_for": [], "subdir_notes": []
    });
    json!({"content": [{"type": "text", "text": text.to_string()}], "stop_reason": "end_turn"})
}

impl State {
    fn reply_for(&self, dir: &str) -> Reply {
        self.bad.get(dir).copied().unwrap_or(Reply::Good)
    }

    fn respond(&mut self, method: &str, path: &str, body: &str) -> (u16, String) {
        if self.unauthorized {
            return (401, json!({"type": "error"}).to_string());
        }
        if method == "GET" && self.overloaded > 0 {
            self.overloaded -= 1;
            return (529, json!({"type": "error"}).to_string());
        }
        let prompt = |params: &Value| {
            let text = params["messages"][0]["content"].as_str().unwrap();
            (directory_of(text), text.to_string())
        };
        let tail: Vec<&str> = path.trim_start_matches("/v1/messages").split('/').collect();
        match (method, tail.as_slice()) {
            ("POST", [""]) => {
                let (dir, text) = prompt(&serde_json::from_str(body).unwrap());
                let reply = message(&dir, self.reply_for(&dir));
                self.asked.push((dir, text));
                (200, reply.to_string())
            }
            ("POST", ["", "batches"]) => {
                let body: Value = serde_json::from_str(body).unwrap();
                let mut batch = Vec::new();
                for entry in body["requests"].as_array().unwrap() {
                    let (dir, text) = prompt(&entry["params"]);
                    self.asked.push((dir.clone(), text));
                    batch.push((entry["custom_id"].as_str().unwrap().to_string(), dir));
                }
                self.batches.push(batch);
                self.polls = 0;
                let id = format!("batch_{}", self.batches.len() - 1);
                (
                    200,
                    json!({"id": id, "processing_status": "in_progress"}).to_string(),
                )
            }
            ("GET", ["", "batches", id]) => {
                self.polls += 1;
                let ended = self.polls > self.pending_polls;
                let status = if ended { "ended" } else { "in_progress" };
                (
                    200,
                    json!({"id": id, "processing_status": status}).to_string(),
                )
            }
            ("GET", ["", "batches", id, "results"]) => {
                let n: usize = id.trim_start_matches("batch_").parse().unwrap();
                // The real API does not promise submission order either.
                let lines = self.batches[n].iter().rev().filter_map(|(id, dir)| {
                    let result = match self.reply_for(dir) {
                        Reply::Missing => return None,
                        Reply::Unsuccessful(kind) => json!({"type": kind}),
                        reply => json!({"type": "succeeded", "message": message(dir, reply)}),
                    };
                    Some(json!({"custom_id": id, "result": result}).to_string() + "\n")
                });
                (200, lines.collect())
            }
            _ => (404, "{}".to_string()),
        }
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut parts = first.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let body = String::from_utf8(body).unwrap();
    let (status, reply) = state.lock().unwrap().respond(method, path, &body);
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

impl FakeApi {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = serve(stream, &shared);
            }
        });
        FakeApi { base, state }
    }

    fn set_bad(&self, bad: &[(&str, Reply)]) {
        self.state.lock().unwrap().bad = bad.iter().map(|(d, r)| (d.to_string(), *r)).collect();
    }

    /// Directories asked about since the last call, sorted.
    fn take_asked(&self) -> Vec<String> {
        let asked = std::mem::take(&mut self.state.lock().unwrap().asked);
        let mut dirs: Vec<String> = asked.into_iter().map(|(d, _)| d).collect();
        dirs.sort();
        dirs
    }

    fn mapgen(&self, repo: &Path, out: &Path, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mapgen"))
            .args(["--derived-from", "sha", "--api-base", &self.base])
            .arg("--root")
            .arg(repo)
            .arg("--out")
            .arg(out)
            .args(extra)
            .env("ANTHROPIC_API_KEY", "not-a-real-key")
            .env("NO_PROXY", "127.0.0.1")
            .output()
            .unwrap()
    }

    fn batch_llm(&self) -> HttpLlm {
        HttpLlm {
            api_key: "not-a-real-key".into(),
            model: "test-model".into(),
            effort: None,
            use_batch: true,
            api_base: self.base.clone(),
            poll_interval: Duration::from_millis(5),
        }
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Repository with one source file in each of the given directories.
fn repo_with(dirs: &[&str]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    for dir in dirs {
        write(repo.path(), &format!("{dir}/x.py"), "def x(): pass\n");
    }
    repo
}

fn has_map(out: &Path, dir: &str) -> bool {
    out.join(dir).join("_map.md").exists()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{}", stderr(output));
}

/// The failed directories listed at the end of the run.
fn reported(output: &Output) -> Vec<String> {
    let text = stderr(output);
    let list = text.rsplit_once("have no new map this run:\n");
    let (_, list) = list.unwrap_or_else(|| panic!("no failure list in {text:?}"));
    list.lines().map(|l| l.trim().to_string()).collect()
}

#[test]
fn a_reply_without_text_fails_only_its_own_directory() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b", "c"]);
    let out = tempfile::tempdir().unwrap();
    api.set_bad(&[("b", Reply::NoText)]);

    let result = api.mapgen(repo.path(), out.path(), &[]);

    assert_eq!(
        api.take_asked(),
        ["", "a", "b", "c"],
        "every directory is tried"
    );
    for dir in ["", "a", "c"] {
        assert!(has_map(out.path(), dir), "{dir:?} should have a map");
    }
    assert!(!has_map(out.path(), "b"));
    assert_eq!(result.status.code(), Some(1), "CI has to notice");
    assert_eq!(reported(&result), ["b"]);
}

#[test]
fn a_rerun_asks_only_about_what_failed() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b", "c"]);
    let out = tempfile::tempdir().unwrap();
    api.set_bad(&[("b", Reply::NoText)]);
    api.mapgen(repo.path(), out.path(), &[]);
    api.take_asked();

    // Still failing: nothing but the failed directory is paid for again.
    let result = api.mapgen(repo.path(), out.path(), &[]);
    assert_eq!(api.take_asked(), ["b"]);
    assert_eq!(result.status.code(), Some(1));

    // Recovered: the root is refreshed too, since its map describes b.
    api.set_bad(&[]);
    assert_success(&api.mapgen(repo.path(), out.path(), &[]));
    assert_eq!(api.take_asked(), ["", "b"]);

    assert_success(&api.mapgen(repo.path(), out.path(), &[]));
    assert!(api.take_asked().is_empty());
}

/// The parent's own files are unchanged and its child is already up to date by
/// the time of the rerun, so only a record of the child can show it is stale.
#[test]
fn a_failed_parent_of_a_regenerated_child_is_retried() {
    let api = FakeApi::start();
    let repo = repo_with(&["other", "p", "p/child"]);
    let out = tempfile::tempdir().unwrap();
    assert_success(&api.mapgen(repo.path(), out.path(), &[]));
    api.take_asked();

    write(repo.path(), "p/child/x.py", "def changed(): pass\n");
    api.set_bad(&[("p", Reply::NoText)]);
    let result = api.mapgen(repo.path(), out.path(), &[]);
    assert_eq!(reported(&result), ["p"]);
    assert_eq!(
        api.take_asked(),
        ["p", "p/child"],
        "the root sees the same p as before"
    );

    api.set_bad(&[]);
    assert_success(&api.mapgen(repo.path(), out.path(), &[]));
    assert_eq!(api.take_asked(), ["", "p"]);
}

#[test]
fn a_failed_directory_keeps_its_old_map_and_its_place_in_the_parent() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b"]);
    let out = tempfile::tempdir().unwrap();
    api.mapgen(repo.path(), out.path(), &[]);
    let before = fs::read_to_string(out.path().join("b/_map.md")).unwrap();
    api.take_asked();

    write(repo.path(), "b/x.py", "def changed(): pass\n");
    write(repo.path(), "top.py", "def top(): pass\n");
    api.set_bad(&[("b", Reply::NoText)]);
    let result = api.mapgen(repo.path(), out.path(), &[]);

    assert_eq!(reported(&result), ["b"]);
    let after = fs::read_to_string(out.path().join("b/_map.md")).unwrap();
    assert_eq!(before, after);
    let state = api.state.lock().unwrap();
    let (_, root_prompt) = state.asked.iter().find(|(d, _)| d.is_empty()).unwrap();
    assert!(root_prompt.contains("  b: About <b>."), "{root_prompt}");
}

/// A bad key would fail every directory, so it stops the run at once.
#[test]
fn a_rejected_key_still_stops_the_run() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b"]);
    let out = tempfile::tempdir().unwrap();
    api.state.lock().unwrap().unauthorized = true;
    let result = api.mapgen(repo.path(), out.path(), &[]);
    assert_eq!(result.status.code(), Some(1));
    assert!(stderr(&result).contains("401"), "{}", stderr(&result));
}

#[test]
fn batch_mode_submits_one_batch_per_depth_and_waits_for_it() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b", "c", "a/deep", "b/[slug]"]);
    let out = tempfile::tempdir().unwrap();
    api.state.lock().unwrap().pending_polls = 2;

    let (maps, _) = run(
        repo.path(),
        out.path(),
        "sha",
        &api.batch_llm(),
        &BTreeMap::new(),
    )
    .unwrap();

    // Replies come back in reverse order and must still land where they belong.
    for (dir, map) in &maps {
        assert_eq!(map.what, format!("About <{dir}>."));
        let text = fs::read_to_string(out.path().join(dir).join("_map.md")).unwrap();
        assert_eq!(&parse(&text).unwrap(), map);
    }
    assert_eq!(maps.len(), 6);
    let state = api.state.lock().unwrap();
    let sizes: Vec<usize> = state.batches.iter().map(Vec::len).collect();
    assert_eq!(sizes, [2, 3, 1], "deepest first, one batch per depth");
    assert_eq!(state.polls, 3);
}

#[test]
fn batch_entries_that_fail_are_reported_and_retried_alone() {
    let api = FakeApi::start();
    let bad = [
        ("canceled", Reply::Unsuccessful("canceled")),
        ("errored", Reply::Unsuccessful("errored")),
        ("expired", Reply::Unsuccessful("expired")),
        ("missing", Reply::Missing),
        ("refused", Reply::NoText),
    ];
    let names: Vec<&str> = bad.iter().map(|(d, _)| *d).collect();
    let repo = repo_with(&[&names[..], &["good", "well"][..]].concat());
    let out = tempfile::tempdir().unwrap();
    api.set_bad(&bad);

    let result = api.mapgen(repo.path(), out.path(), &["--batch"]);
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(reported(&result), names);
    for dir in ["", "good", "well"] {
        assert!(has_map(out.path(), dir), "{dir:?} should have a map");
    }
    assert!(names.iter().all(|dir| !has_map(out.path(), dir)));

    api.take_asked();
    api.set_bad(&[]);
    assert_success(&api.mapgen(repo.path(), out.path(), &["--batch"]));
    assert_eq!(api.take_asked(), [&[""][..], &names[..]].concat());
}

#[test]
fn a_fully_expired_batch_fails_the_run_and_keeps_old_maps() {
    let api = FakeApi::start();
    let repo = repo_with(&["a", "b"]);
    let out = tempfile::tempdir().unwrap();
    assert_success(&api.mapgen(repo.path(), out.path(), &["--batch"]));
    let old = fs::read_to_string(out.path().join("a/_map.md")).unwrap();

    write(repo.path(), "a/x.py", "def changed(): pass\n");
    write(repo.path(), "b/x.py", "def changed(): pass\n");
    let expired = Reply::Unsuccessful("expired");
    api.set_bad(&[("a", expired), ("b", expired), ("", expired)]);
    let result = api.mapgen(repo.path(), out.path(), &["--batch"]);
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(reported(&result), ["a", "b"]);
    assert!(stderr(&result).contains("expired"), "{}", stderr(&result));
    assert_eq!(
        fs::read_to_string(out.path().join("a/_map.md")).unwrap(),
        old
    );
}

/// The batch is already paid for, so one failed poll must not abandon it.
#[test]
fn a_brief_outage_while_polling_does_not_lose_the_batch() {
    let api = FakeApi::start();
    let repo = repo_with(&["a"]);
    let out = tempfile::tempdir().unwrap();
    api.state.lock().unwrap().overloaded = 2;
    let none: BTreeMap<String, DirMap> = BTreeMap::new();
    let (maps, _) = run(repo.path(), out.path(), "sha", &api.batch_llm(), &none).unwrap();
    assert_eq!(maps.len(), 2);
    assert_eq!(
        api.state.lock().unwrap().batches.len(),
        2,
        "nothing is resubmitted"
    );
}
