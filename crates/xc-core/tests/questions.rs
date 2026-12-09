//! Questions a job asks (backlog API-6): every answer, every scope, the
//! revision rule, timeouts, cancellation while a question waits, and the
//! policies that answer without asking.

use filetime::FileTime;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use xc_core::ErrorKind;
use xc_core::job::{self, Create, Engine, Extract, JobHandle, JobResult, Request, Status};
use xc_core::progress::{Event, Progress};
use xc_core::questions::{
    Answer, FileKind, OnConflict, Options, Question, QuestionKind, Resolution, Scope,
};

/// An archive of `files` (name, contents), stored under names relative to
/// the archive's source directory once `strip` components are removed.
struct Fixture {
    _dir: tempfile::TempDir,
    archive: PathBuf,
    strip: usize,
    out: PathBuf,
}

fn fixture(files: &[(&str, &str)]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    for (name, contents) in files {
        let path = source.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if name.ends_with('/') {
            fs::create_dir_all(&path).unwrap();
        } else {
            fs::write(&path, contents).unwrap();
        }
    }
    let archive = dir.path().join("in.tar");
    Engine::new()
        .run(Request::Create(Create {
            archive: archive.clone(),
            sources: vec![source.clone()],
            format: None,
            level: None,
            overwrite: false,
        }))
        .into_outcome()
        .unwrap();
    // Absolute sources keep their path, less the leading `/`.
    let strip = source
        .components()
        .filter(|part| matches!(part, std::path::Component::Normal(_)))
        .count();
    let out = dir.path().join("out");
    fs::create_dir(&out).unwrap();
    Fixture {
        _dir: dir,
        archive,
        strip,
        out,
    }
}

impl Fixture {
    fn request(&self, conflicts: OnConflict) -> Request {
        Request::Extract(Extract {
            archive: self.archive.clone(),
            destination: self.out.clone(),
            conflicts,
            strip_components: self.strip,
            members: vec![],
            keep_going: false,
        })
    }

    fn existing(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.out.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.out.join(name)).unwrap()
    }
}

/// Start `request`, answer each question with `answer`, and return the
/// result and the questions asked.
fn answering(
    request: Request,
    options: Options,
    mut answer: impl FnMut(&JobHandle, &Question) -> Option<Answer>,
) -> (JobResult, Vec<Question>) {
    let handle = Engine::new().start_with(request, options).unwrap();
    let mut questions = Vec::new();
    while let Some(event) = handle.events().recv() {
        if let Event::Question(question) = event {
            if let Some(reply) = answer(&handle, &question) {
                handle.answer(question.id, reply).unwrap();
            }
            questions.push(question);
        }
    }
    (handle.wait(), questions)
}

fn conflict_path(question: &Question) -> &Path {
    match &question.kind {
        QuestionKind::Conflict(conflict) => &conflict.path,
        other => panic!("not a conflict: {other:?}"),
    }
}

fn resolve(resolution: Resolution, scope: Scope) -> Option<Answer> {
    Some(Answer::Conflict { resolution, scope })
}

#[test]
fn every_resolution_does_what_it_says() {
    let fx = fixture(&[
        ("a", "new a"),
        ("b", "new b"),
        ("c.txt", "new c"),
        ("d", "new d"),
        ("e", "new e"),
        ("f", "new f"),
    ]);
    for name in ["a", "b", "c.txt", "d", "e", "f"] {
        fx.existing(name, &format!("old {name}"));
    }
    // `e` is older than the archive's copy, `f` newer.
    xc_core::times::set_file_mtime(fx.out.join("e"), FileTime::from_unix_time(1000, 0)).unwrap();
    xc_core::times::set_file_mtime(fx.out.join("f"), FileTime::from_unix_time(4_000_000_000, 0))
        .unwrap();

    let (result, questions) = answering(fx.request(OnConflict::Ask), Options::default(), |_, q| {
        let QuestionKind::Conflict(conflict) = &q.kind else {
            panic!("{q:?}")
        };
        assert_eq!(conflict.kind().existing, FileKind::File);
        assert_eq!(conflict.incoming.size, 5);
        assert_eq!(
            conflict.existing.size,
            4 + conflict.path.as_os_str().len() as u64
        );
        let resolution = match conflict.path.to_str().unwrap() {
            "a" => Resolution::Replace,
            "b" => Resolution::Skip,
            "c.txt" => {
                assert_eq!(conflict.keep_both_name, Path::new("c (1).txt"));
                Resolution::KeepBoth
            }
            "d" => Resolution::Rename {
                name: "d.renamed".into(),
            },
            "e" | "f" => Resolution::ReplaceIfNewer,
            other => panic!("unexpected conflict {other}"),
        };
        resolve(resolution, Scope::Item)
    });
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    assert_eq!(questions.len(), 6);
    assert_eq!(fx.read("a"), "new a");
    assert_eq!(fx.read("b"), "old b");
    assert_eq!(fx.read("c.txt"), "old c.txt");
    assert_eq!(fx.read("c (1).txt"), "new c");
    assert_eq!(fx.read("d"), "old d");
    assert_eq!(fx.read("d.renamed"), "new d");
    assert_eq!(fx.read("e"), "new e");
    assert_eq!(fx.read("f"), "old f");
    let mut skipped: Vec<_> = result
        .skipped
        .iter()
        .map(|entry| entry.path.file_name().unwrap().to_owned())
        .collect();
    skipped.sort();
    assert_eq!(skipped, ["b", "f"]);
    assert!(
        result
            .skipped
            .iter()
            .all(|entry| entry.reason.kind == ErrorKind::Conflict)
    );
    // a, c (1).txt, d.renamed and e, and the source directory itself.
    assert_eq!(result.entries, 5);
}

#[test]
fn cancel_as_an_answer_cancels_the_job() {
    let fx = fixture(&[("a", "new a"), ("b", "new b")]);
    fx.existing("a", "old a");
    let (result, questions) = answering(fx.request(OnConflict::Ask), Options::default(), |_, _| {
        resolve(Resolution::Cancel, Scope::Job)
    });
    assert_eq!(result.status, Status::Cancelled, "{result:?}");
    assert_eq!(questions.len(), 1);
    assert_eq!(fx.read("a"), "old a");
}

#[test]
fn scoped_answers_reach_only_their_directory_or_conflict_kind() {
    let fx = fixture(&[
        ("x/1", "new x1"),
        ("x/2", "new x2"),
        ("y/1", "new y1"),
        ("y/2", "new y2"),
        ("z/3", "new z3"),
    ]);
    for name in ["x/1", "x/2", "y/1", "y/2"] {
        fx.existing(name, "old");
    }
    // An incoming directory where a file exists: another kind of conflict.
    fx.existing("z", "a file");

    // The walk visits x and y in either order. The first file conflict is
    // skipped for its directory; the first in the other directory replaces
    // for the rest of the job.
    let mut first: Option<PathBuf> = None;
    let (result, questions) = answering(fx.request(OnConflict::Ask), Options::default(), |_, q| {
        let path = conflict_path(q);
        if path == Path::new("z") {
            return resolve(Resolution::KeepBoth, Scope::Item);
        }
        let directory = path.parent().unwrap().to_owned();
        match &first {
            None => {
                first = Some(directory);
                resolve(Resolution::Skip, Scope::Directory)
            }
            Some(skipped) => {
                assert_ne!(skipped, &directory, "the directory's answer was ignored");
                resolve(Resolution::Replace, Scope::Job)
            }
        }
    });
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    let asked: Vec<_> = questions.iter().map(conflict_path).collect();
    // One question per directory for the file conflicts, and the
    // directory-over-file conflict asked despite the job-wide answer.
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(asked.contains(&Path::new("z")), "{asked:?}");
    let skipped = first.unwrap();
    let replaced = if skipped == Path::new("x") { "y" } else { "x" };
    for n in ["1", "2"] {
        assert_eq!(fx.read(&format!("{}/{n}", skipped.display())), "old");
        assert_eq!(
            fx.read(&format!("{replaced}/{n}")),
            format!("new {replaced}{n}")
        );
    }
    // The kept-both directory takes what was below it.
    assert_eq!(fx.read("z"), "a file");
    assert_eq!(fx.read("z (1)/3"), "new z3");
}

#[test]
fn a_conflict_that_changed_while_asked_is_asked_again() {
    let fx = fixture(&[("a", "new a")]);
    let existing = fx.existing("a", "old a");
    let (result, questions) = answering(fx.request(OnConflict::Ask), Options::default(), |_, q| {
        let QuestionKind::Conflict(conflict) = &q.kind else {
            panic!("{q:?}")
        };
        if conflict.existing.size == 5 {
            // Someone writes to the file before the answer arrives.
            fs::write(&existing, "changed while asked").unwrap();
            resolve(Resolution::Replace, Scope::Job)
        } else {
            assert_eq!(conflict.existing.size, 19);
            resolve(Resolution::Skip, Scope::Item)
        }
    });
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    assert_eq!(questions.len(), 2);
    assert_eq!(fx.read("a"), "changed while asked");
    assert_eq!(result.skipped.len(), 1);
}

#[test]
fn unanswered_questions_time_out_to_skipping() {
    let fx = fixture(&[("a", "new a"), ("b", "new b")]);
    fx.existing("a", "old a");
    fx.existing("b", "old b");
    let started = Instant::now();
    let (result, questions) = answering(
        fx.request(OnConflict::Ask),
        Options {
            timeout: Some(Duration::from_millis(100)),
        },
        |_, _| None,
    );
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    assert_eq!(questions.len(), 2);
    assert_eq!(result.skipped.len(), 2);
    assert_eq!(fx.read("a"), "old a");
}

#[test]
fn cancelling_while_a_question_waits_ends_the_job() {
    let fx = fixture(&[("a", "new a")]);
    fx.existing("a", "old a");
    let mut cancelled = None;
    let (result, questions) =
        answering(fx.request(OnConflict::Ask), Options::default(), |job, _| {
            cancelled = Some(Instant::now());
            job.cancel();
            None
        });
    assert!(cancelled.unwrap().elapsed() < Duration::from_secs(1));
    assert_eq!(result.status, Status::Cancelled, "{result:?}");
    assert_eq!(questions.len(), 1);
    assert_eq!(fx.read("a"), "old a");
}

#[test]
fn answers_that_do_not_fit_are_refused_and_the_question_stays() {
    let fx = fixture(&[("a", "new a")]);
    fx.existing("a", "old a");
    let (result, _) = answering(fx.request(OnConflict::Ask), Options::default(), |job, q| {
        let wrong_scope = Answer::Conflict {
            resolution: Resolution::Rename { name: "b".into() },
            scope: Scope::Job,
        };
        let error = job.answer(q.id, wrong_scope).unwrap_err();
        assert_eq!(error.kind(), &ErrorKind::InvalidRequest);
        let error = job.answer(q.id, Answer::Confirm { yes: true }).unwrap_err();
        assert_eq!(error.kind(), &ErrorKind::InvalidRequest);
        let other = xc_core::questions::QuestionId(q.id.0 + 7);
        let error = job.answer(other, Answer::Skip).unwrap_err();
        assert_eq!(error.kind(), &ErrorKind::InvalidRequest);
        resolve(Resolution::Replace, Scope::Item)
    });
    assert_eq!(result.status, Status::Succeeded, "{result:?}");
    assert_eq!(fx.read("a"), "new a");
}

#[test]
fn policies_settle_conflicts_without_asking() {
    for (policy, a, extra, status) in [
        (OnConflict::Replace, "new a", None, Status::Succeeded),
        (OnConflict::Skip, "old a", None, Status::Succeeded),
        (
            OnConflict::KeepBoth,
            "old a",
            Some("a (1)"),
            Status::Succeeded,
        ),
        (OnConflict::ReplaceIfNewer, "new a", None, Status::Succeeded),
        (OnConflict::Fail, "old a", None, Status::Failed),
    ] {
        let fx = fixture(&[("a", "new a")]);
        let existing = fx.existing("a", "old a");
        xc_core::times::set_file_mtime(&existing, FileTime::from_unix_time(1000, 0)).unwrap();
        let (result, questions) = answering(fx.request(policy), Options::default(), |_, q| {
            panic!("{policy:?} asked {q:?}")
        });
        assert!(questions.is_empty());
        assert_eq!(result.status, status, "{policy:?}: {result:?}");
        assert_eq!(fx.read("a"), a, "{policy:?}");
        if let Some(extra) = extra {
            assert_eq!(fx.read(extra), "new a");
        }
        if policy == OnConflict::Fail {
            assert_eq!(result.error.unwrap().kind, ErrorKind::Conflict);
        }
    }
}

#[test]
fn callers_that_cannot_answer_cannot_start_a_job_that_asks() {
    let fx = fixture(&[("a", "new a")]);
    let request = fx.request(OnConflict::Ask);
    let result = Engine::new().run(request.clone());
    assert_eq!(result.status, Status::Failed);
    assert_eq!(result.error.unwrap().kind, ErrorKind::InvalidRequest);
    let error = job::run(&request, None, &Progress::default()).unwrap_err();
    assert_eq!(error.kind(), &ErrorKind::InvalidRequest);
}

#[test]
fn questions_and_answers_round_trip_through_json() {
    let fx = fixture(&[("a.txt", "new a")]);
    fx.existing("a.txt", "old a");
    let (_, questions) = answering(fx.request(OnConflict::Ask), Options::default(), |_, _| {
        resolve(Resolution::Skip, Scope::Item)
    });
    let json = serde_json::to_string(&questions[0]).unwrap();
    assert!(json.contains(r#""question":"conflict""#), "{json}");
    assert!(json.contains(r#""keep_both_name":"a (1).txt""#), "{json}");
    let back: Question = serde_json::from_str(&json).unwrap();
    assert_eq!(back, questions[0]);
    let event = serde_json::to_string(&Event::Question(questions[0].clone())).unwrap();
    assert!(
        event.starts_with(r#"{"event":"question","data":{"id":1,"#),
        "{event}"
    );

    let answer: Answer = serde_json::from_str(
        r#"{"answer": "conflict", "resolution": {"resolution": "rename", "name": "b"}}"#,
    )
    .unwrap();
    assert_eq!(
        answer,
        Answer::Conflict {
            resolution: Resolution::Rename { name: "b".into() },
            scope: Scope::Item
        }
    );
}
