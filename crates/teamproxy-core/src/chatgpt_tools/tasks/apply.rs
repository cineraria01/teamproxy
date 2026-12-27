//! Writing a task's changes into the user's folder. Only the person at this computer does this
//! (CLI, app); ChatGPT has no tool for it. All or nothing: every file is checked first, and a
//! write that fails puts back what was written before it. git is never touched.

use std::io::Read as _;
use std::path::Path;

use super::super::access::{check_new_file, relative_parts};
use super::super::config;
use super::copy::sha256;
use super::store::{self, Change, ChangeKind, TaskRecord, TaskState};

/// Why a file stands in the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// Its content is not what it was when the task was given.
    Changed,
    /// It is gone.
    Missing,
    /// Something is already where a new file should go.
    Occupied,
    /// A link, or something else that is no regular file, is on the way.
    Link,
    Unreadable,
}

impl ConflictKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Missing => "missing",
            Self::Occupied => "occupied",
            Self::Link => "link",
            Self::Unreadable => "unreadable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Changed => "맡긴 뒤에 내용이 바뀌었습니다",
            Self::Missing => "맡긴 뒤에 없어졌습니다",
            Self::Occupied => "새 파일 자리에 이미 다른 것이 있습니다",
            Self::Link => "심볼릭 링크이거나 일반 파일이 아닙니다",
            Self::Unreadable => "읽지 못했습니다",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: String,
    pub kind: ConflictKind,
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("없는 작업입니다.")]
    NotFound,
    #[error("지금 할 수 없는 작업입니다(상태: {}).", .0.label_ko())]
    NotReady(TaskState),
    #[error("다른 적용이 진행 중입니다.")]
    Busy,
    #[error("이 작업의 폴더가 더는 허용한 폴더가 아니거나 자리가 바뀌었습니다: {0}")]
    FolderGone(String),
    #[error("아무것도 쓰지 않았습니다. 이 파일들 때문입니다:{}", conflict_lines(.0))]
    Conflicts(Vec<Conflict>),
    #[error("{path}을(를) 쓰지 못해 이번에 쓴 것을 모두 되돌렸습니다: {why}")]
    RolledBack { path: String, why: String },
    #[error("{path}을(를) 쓰지 못했고({why}), 이 파일들은 되돌리지 못했습니다: {}. `git diff`로 확인하세요.", .left.join(", "))]
    HalfDone { path: String, why: String, left: Vec<String> },
    #[error("{0:#}")]
    Other(anyhow::Error),
}

fn conflict_lines(conflicts: &[Conflict]) -> String {
    conflicts.iter().map(|c| format!("\n  - {}: {}", c.path, c.kind.message())).collect()
}

impl ApplyError {
    /// The error as the CLI's JSON and the app tell it apart.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotReady(_) => "not_ready",
            Self::Busy => "busy",
            Self::FolderGone(_) => "folder_gone",
            Self::Conflicts(_) => "conflicts",
            Self::RolledBack { .. } => "rolled_back",
            Self::HalfDone { .. } => "half_done",
            Self::Other(_) => "error",
        }
    }
}

impl From<anyhow::Error> for ApplyError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

/// What is at a path of the folder now.
enum Now {
    Nothing,
    File { content: Vec<u8>, executable: bool },
}

impl Now {
    /// Whether this is the content with that hash; no hash stands for no file.
    fn is(&self, sha: Option<&str>) -> bool {
        match self {
            Self::Nothing => sha.is_none(),
            Self::File { content, .. } => sha.is_some_and(|sha| sha == sha256(content)),
        }
    }
}

fn look(root: &Path, path: &str) -> Result<Now, ConflictKind> {
    let parts = relative_parts(path).map_err(|_| ConflictKind::Link)?;
    match teamproxy_platform::open_regular_beneath(root, &parts) {
        Ok(Some(mut file)) => {
            let meta = file.metadata().map_err(|_| ConflictKind::Unreadable)?;
            let mut content = Vec::new();
            file.read_to_end(&mut content).map_err(|_| ConflictKind::Unreadable)?;
            Ok(Now::File { content, executable: teamproxy_platform::is_executable(&meta) })
        }
        Ok(None) => Err(ConflictKind::Link),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Now::Nothing),
        Err(_) => Err(ConflictKind::Unreadable),
    }
}

/// What is there now when `change` can be made, or `None` when it is made already — which only
/// counts while `finishing` an apply that was cut short.
fn judge(root: &Path, change: &Change, finishing: bool) -> Result<Option<Now>, ConflictKind> {
    let adds = change.kind == ChangeKind::Added;
    if adds && check_new_file(&change.path).is_err() {
        return Err(ConflictKind::Link);
    }
    let now = look(root, &change.path)?;
    if now.is(change.base_sha256.as_deref()) {
        return Ok(Some(now));
    }
    if finishing && now.is(change.new_sha256.as_deref()) {
        return Ok(None);
    }
    Err(match now {
        _ if adds => ConflictKind::Occupied,
        Now::Nothing => ConflictKind::Missing,
        Now::File { .. } => ConflictKind::Changed,
    })
}

/// A change that was written, and what it takes to undo it.
struct Done<'a> {
    change: &'a Change,
    before: Now,
    made_dirs: Vec<String>,
}

/// Make one change. `done` gets it as soon as it is in the folder, also when an error follows (the
/// disk did not confirm it).
fn write<'a>(
    root: &Path,
    change: &'a Change,
    before: Now,
    content: &[u8],
    done: &mut Vec<Done<'a>>,
) -> std::io::Result<()> {
    let parts: Vec<&str> = change.path.split('/').collect();
    let written = match change.kind {
        ChangeKind::Added => teamproxy_platform::create_beneath(root, &parts, content, change.executable),
        ChangeKind::Modified => {
            teamproxy_platform::replace_beneath(root, &parts, content, change.executable).map(|()| Vec::new())
        }
        ChangeKind::Deleted => teamproxy_platform::remove_beneath(root, &parts).map(|()| Vec::new()),
    };
    let there = || look(root, &change.path).is_ok_and(|now| now.is(change.new_sha256.as_deref()));
    if written.is_ok() || there() {
        let made_dirs = written.as_ref().map(Vec::clone).unwrap_or_default();
        done.push(Done { change, before, made_dirs });
    }
    written.map(drop)
}

/// Undo one written change; `false` when that failed or somebody changed the file since.
fn take_back(root: &Path, done: &Done<'_>) -> bool {
    let change = done.change;
    if !look(root, &change.path).is_ok_and(|now| now.is(change.new_sha256.as_deref())) {
        return false;
    }
    let parts: Vec<&str> = change.path.split('/').collect();
    let undone = match &done.before {
        Now::Nothing => teamproxy_platform::remove_beneath(root, &parts),
        Now::File { content, executable } if change.kind == ChangeKind::Deleted => {
            teamproxy_platform::create_beneath(root, &parts, content, *executable).map(drop)
        }
        Now::File { content, executable } => teamproxy_platform::replace_beneath(root, &parts, content, *executable),
    };
    for dir in done.made_dirs.iter().rev() {
        let parts: Vec<&str> = dir.split('/').collect();
        // One that is not empty has been put to use by somebody else.
        let _ = teamproxy_platform::remove_empty_dir_beneath(root, &parts);
    }
    undone.is_ok()
}

fn check_folder(dir: &Path, task: &TaskRecord) -> Result<(), ApplyError> {
    let same_place = std::fs::canonicalize(&task.folder)
        .is_ok_and(|real| teamproxy_platform::strip_windows_verbatim(&real) == task.folder);
    if same_place && task.is_for(&config::load(dir)?.folders) {
        return Ok(());
    }
    Err(ApplyError::FolderGone(task.folder.display().to_string()))
}

/// The task `id`, with nobody else applying or discarding until the lock is dropped.
fn take(dir: &Path, id: &str) -> Result<(TaskRecord, teamproxy_platform::PrivateFileLock), ApplyError> {
    store::load(dir, id).ok_or(ApplyError::NotFound)?;
    let lock = teamproxy_platform::try_lock_private_file(&store::tasks_dir(dir).join("apply.lock"))
        .map_err(anyhow::Error::from)?
        .ok_or(ApplyError::Busy)?;
    Ok((store::load(dir, id).ok_or(ApplyError::NotFound)?, lock))
}

fn set_state(dir: &Path, id: &str, state: TaskState) -> Result<TaskRecord, ApplyError> {
    Ok(store::update(dir, id, |t| {
        t.state = state;
        Ok(())
    })?)
}

/// Write the changes of the finished task `id` into its folder, once. An apply that was cut short
/// (power loss) is finished by calling it again.
pub fn apply(dir: &Path, id: &str) -> Result<TaskRecord, ApplyError> {
    apply_with(dir, id, &mut |_| Ok(()))
}

/// `before_write` runs in front of every file; tests make it fail or change something.
fn apply_with(
    dir: &Path,
    id: &str,
    before_write: &mut dyn FnMut(&str) -> std::io::Result<()>,
) -> Result<TaskRecord, ApplyError> {
    let (task, _lock) = take(dir, id)?;
    let finishing = task.state == TaskState::Applying;
    if !finishing && task.state != TaskState::Completed {
        return Err(ApplyError::NotReady(task.state));
    }
    check_folder(dir, &task)?;
    let root = task.folder.as_path();

    let (mut todo, mut conflicts) = (Vec::new(), Vec::new());
    for (i, change) in task.changes.iter().enumerate() {
        match judge(root, change, finishing) {
            Ok(None) => {}
            Ok(Some(_)) => todo.push((change, store::content(dir, id, i, change)?)),
            Err(kind) => conflicts.push(Conflict { path: change.path.clone(), kind }),
        }
    }
    if !conflicts.is_empty() {
        return Err(ApplyError::Conflicts(conflicts));
    }

    set_state(dir, id, TaskState::Applying)?;
    let mut done: Vec<Done<'_>> = Vec::new();
    for (change, content) in &todo {
        // Looked at once more right before it is written: checking many files takes a while.
        let written = before_write(&change.path)
            .map_err(|e| e.to_string())
            .and_then(|()| judge(root, change, false).map_err(|kind| kind.message().to_string()))
            .and_then(|now| {
                write(root, change, now.unwrap_or(Now::Nothing), content, &mut done).map_err(|e| e.to_string())
            });
        let Err(why) = written else {
            continue;
        };
        let path = change.path.clone();
        let left: Vec<String> =
            done.iter().rev().filter(|d| !take_back(root, d)).map(|d| d.change.path.clone()).collect();
        if !left.is_empty() {
            return Err(ApplyError::HalfDone { path, why, left });
        }
        set_state(dir, id, task.state)?;
        return Err(ApplyError::RolledBack { path, why });
    }
    set_state(dir, id, TaskState::Applied)
}

/// Throw away the changes of an ended task. Its record stays in the list.
pub fn discard(dir: &Path, id: &str) -> Result<TaskRecord, ApplyError> {
    let (task, _lock) = take(dir, id)?;
    if matches!(task.state, TaskState::Running | TaskState::Applying | TaskState::Applied) {
        return Err(ApplyError::NotReady(task.state));
    }
    store::remove_changes(dir, id)?;
    Ok(store::update(dir, id, |t| {
        t.state = TaskState::Discarded;
        t.changes.clear();
        Ok(())
    })?)
}

#[cfg(test)]
mod tests {
    use super::super::copy::Changes;
    use super::*;
    use std::path::PathBuf;

    struct Scene {
        _tmp: tempfile::TempDir,
        state: PathBuf,
        repo: PathBuf,
        id: String,
    }

    /// Whether files can be written this way here (not on Windows).
    fn supported(root: &Path) -> bool {
        teamproxy_platform::create_beneath(root, &["probe"], b"", false).is_ok()
    }

    /// A finished task that changes `a`, adds `new/b` and deletes `c`, in this order.
    fn scene() -> Option<Scene> {
        let tmp = tempfile::tempdir().unwrap();
        let root = teamproxy_platform::strip_windows_verbatim(&std::fs::canonicalize(tmp.path()).unwrap());
        if !supported(&root) {
            return None;
        }
        let (state, repo) = (root.join("state"), root.join("app"));
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(repo.join("a"), "a").unwrap();
        std::fs::write(repo.join("c"), "c").unwrap();
        config::update(&state, |cfg| {
            cfg.folders.push(config::AllowedFolder { name: "app".into(), path: repo.clone() });
            Ok(())
        })
        .unwrap();
        let change = |path: &str, kind, old: Option<&str>, new: Option<&str>| Change {
            path: path.into(),
            kind,
            base_sha256: old.map(|t| sha256(t.as_bytes())),
            new_sha256: new.map(|t| sha256(t.as_bytes())),
            executable: false,
            executable_changed: false,
            binary: false,
        };
        let list = vec![
            change("a", ChangeKind::Modified, Some("a"), Some("A")),
            change("new/b", ChangeKind::Added, None, Some("B")),
            change("c", ChangeKind::Deleted, Some("c"), None),
        ];
        let task = TaskRecord { changes: list.clone(), ..store::sample("app", &repo) };
        store::create(&state, &task, "x").unwrap();
        let contents = vec![Some(b"A".to_vec()), Some(b"B".to_vec()), None];
        store::keep_changes(&state, &task.id, &Changes { list, contents, ..Changes::default() }).unwrap();
        Some(Scene { _tmp: tmp, state, repo, id: task.id })
    }

    impl Scene {
        fn files(&self) -> Vec<(String, String)> {
            let mut out: Vec<_> = ["a", "new", "new/b", "c"]
                .iter()
                .filter(|p| self.repo.join(p).exists())
                .map(|p| (p.to_string(), std::fs::read_to_string(self.repo.join(p)).unwrap_or_default()))
                .collect();
            out.sort();
            out
        }

        fn state(&self) -> TaskState {
            store::load(&self.state, &self.id).unwrap().state
        }
    }

    fn files(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    #[test]
    fn a_failure_in_the_middle_puts_everything_back() {
        let Some(s) = scene() else { return };
        for failing in ["a", "new/b", "c"] {
            let mut fail = |path: &str| {
                if path == failing { Err(std::io::Error::other("disk full")) } else { Ok(()) }
            };
            let error = apply_with(&s.state, &s.id, &mut fail).unwrap_err();
            assert!(matches!(&error, ApplyError::RolledBack { path, .. } if path == failing), "{error}");
            assert_eq!(s.files(), files(&[("a", "a"), ("c", "c")]), "{failing}");
            assert_eq!(s.state(), TaskState::Completed);
        }
        apply(&s.state, &s.id).unwrap();
        assert_eq!(s.files(), files(&[("a", "A"), ("new", ""), ("new/b", "B")]));
    }

    /// A file saved between the check of all files and its own turn is not overwritten, and one
    /// saved after it was written is not taken for ours when the rest is put back.
    #[test]
    fn a_file_saved_meanwhile_is_kept() {
        let Some(s) = scene() else { return };
        let repo = s.repo.clone();
        let mut save = |path: &str| {
            if path == "c" {
                std::fs::write(repo.join("c"), "mine")?;
            }
            Ok(())
        };
        assert!(matches!(apply_with(&s.state, &s.id, &mut save), Err(ApplyError::RolledBack { .. })));
        assert_eq!(s.files(), files(&[("a", "a"), ("c", "mine")]));

        std::fs::write(s.repo.join("c"), "c").unwrap();
        let mut save = |path: &str| {
            if path == "c" {
                std::fs::write(repo.join("a"), "mine")?;
                return Err(std::io::Error::other("disk full"));
            }
            Ok(())
        };
        let error = apply_with(&s.state, &s.id, &mut save).unwrap_err();
        assert!(matches!(&error, ApplyError::HalfDone { left, .. } if *left == ["a"]), "{error}");
        assert_eq!(s.files(), files(&[("a", "mine"), ("c", "c")]));
        assert_eq!(s.state(), TaskState::Applying);
    }

    /// As a power loss leaves it: some files written, the record still saying `applying`.
    #[test]
    fn an_apply_that_was_cut_short_is_finished_by_the_next() {
        let Some(s) = scene() else { return };
        set_state(&s.state, &s.id, TaskState::Applying).unwrap();
        std::fs::write(s.repo.join("a"), "A").unwrap();
        std::fs::remove_file(s.repo.join("c")).unwrap();
        assert!(matches!(discard(&s.state, &s.id), Err(ApplyError::NotReady(TaskState::Applying))));
        apply(&s.state, &s.id).unwrap();
        assert_eq!(s.files(), files(&[("a", "A"), ("new", ""), ("new/b", "B")]));
        assert_eq!(s.state(), TaskState::Applied);
    }

    #[test]
    fn a_kept_content_that_was_tampered_with_is_never_written() {
        let Some(s) = scene() else { return };
        let kept = store::tasks_dir(&s.state).join(&s.id).join("files").join("1");
        std::fs::write(kept, "evil").unwrap();
        assert!(matches!(apply(&s.state, &s.id), Err(ApplyError::Other(_))));
        assert_eq!(s.files(), files(&[("a", "a"), ("c", "c")]));
    }
}
