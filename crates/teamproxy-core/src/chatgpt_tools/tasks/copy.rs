//! The copy a task works in, and what it changed there. Into the copy goes the present content of
//! exactly the files ChatGPT may read (`access.rs`), so a secret file is never in it. Nothing is
//! ever written to the user's repository.

use anyhow::{anyhow, bail, Context as _, Result};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::super::access::{check_new_file, open_tracked, relative_parts, Deny};
use super::super::git::{git_command, TrackedFile, TrackedKind};
use super::store::{Change, ChangeKind};

/// Bounds of what one task may change; beyond them its result is not kept.
const MAX_CHANGES: usize = 1000;
const MAX_NEW_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_NEW_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIFF_BYTES: u64 = 32 * 1024 * 1024;
const GIT_LIMIT: Duration = Duration::from_secs(300);

struct BaseFile {
    path: String,
    sha256: String,
    executable: bool,
    binary: bool,
}

/// What went into the copy.
pub(super) struct Base {
    files: Vec<BaseFile>,
    /// Links and submodules of the repository: nothing is added at or below them.
    closed: Vec<String>,
}

impl Base {
    fn is_closed(&self, path: &str) -> bool {
        is_codex_settings(path)
            || self
                .closed
                .iter()
                .any(|c| path.strip_prefix(c.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
    }
}

/// A project's own Codex settings can start programs outside the sandbox (hooks, MCP servers).
/// They are not in the copy, so they count for nothing whatever Codex thinks of the folder.
fn is_codex_settings(path: &str) -> bool {
    path.split('/').any(|name| name.eq_ignore_ascii_case(".codex"))
}

/// What a task changed, ready to be kept.
#[derive(Default)]
pub(super) struct Changes {
    pub list: Vec<Change>,
    /// New content, one per entry of `list` (`None` for a deleted file).
    pub contents: Vec<Option<Vec<u8>>>,
    pub diff: Vec<u8>,
    pub secret_files: usize,
    pub left_out: usize,
    /// All of `contents` together.
    pub bytes: usize,
}

impl Changes {
    fn add(&mut self, change: Change, content: Option<Vec<u8>>) -> Result<()> {
        self.bytes += content.as_ref().map_or(0, Vec::len);
        if self.list.len() == MAX_CHANGES || self.bytes > MAX_NEW_BYTES {
            bail!("바뀐 파일이 너무 많거나 큽니다({MAX_CHANGES}개, {} MiB까지)", MAX_NEW_BYTES / 1024 / 1024);
        }
        self.list.push(change);
        self.contents.push(content);
        Ok(())
    }
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Copy every file ChatGPT may read from `root` into the folder `copy`. `stopped` is asked
/// between files.
pub(super) fn copy_allowed(
    root: &Path,
    tracked: &[TrackedFile],
    copy: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<Base> {
    teamproxy_platform::create_private_dir_all(copy)?;
    let mut base = Base { files: Vec::new(), closed: Vec::new() };
    for file in tracked {
        if stopped() {
            bail!("사본을 만들다 멈췄습니다");
        }
        if file.kind != TrackedKind::Regular {
            base.closed.push(file.path.clone());
            continue;
        }
        if is_codex_settings(&file.path) {
            continue;
        }
        let Ok(opened) = open_tracked(root, file) else {
            continue;
        };
        let into = copy.join(&file.path);
        if let Some(parent) = into.parent() {
            fs::create_dir_all(parent)?;
        }
        match copy_file(opened, &into, &file.path) {
            Ok(done) => base.files.push(done),
            // Two names that a file system without upper and lower case takes for one.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("사본에 쓰지 못했습니다: {}", file.path)),
        }
    }
    Ok(base)
}

fn copy_file(mut from: File, into: &Path, path: &str) -> std::io::Result<BaseFile> {
    let meta = from.metadata()?;
    let mut to = fs::OpenOptions::new().write(true).create_new(true).open(into)?;
    let (mut hash, mut binary) = (Sha256::new(), false);
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        binary |= buf[..n].contains(&0);
        to.write_all(&buf[..n])?;
    }
    let executable = teamproxy_platform::is_executable(&meta);
    if executable {
        fs::set_permissions(into, meta.permissions())?;
    }
    Ok(BaseFile { path: path.to_string(), sha256: hex::encode(hash.finalize()), executable, binary })
}

async fn git(git_dir: &Path, copy: &Path, args: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let mut cmd = git_command(git_dir, copy).map_err(|_| anyhow!("git을 찾지 못했습니다"))?;
    cmd.args(["-c", "core.quotePath=false", "-c", "core.autocrlf=false"]).args(args);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().context("git을 실행하지 못했습니다")?;
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let work = async {
        let feed = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(&input).await?;
            }
            std::io::Result::Ok(())
        };
        let read = async {
            let mut out = Vec::new();
            if let Some(stdout) = stdout {
                stdout.take(MAX_DIFF_BYTES + 1).read_to_end(&mut out).await?;
            }
            std::io::Result::Ok(out)
        };
        let (fed, out) = tokio::join!(feed, read);
        let out = out?;
        if out.len() as u64 > MAX_DIFF_BYTES {
            bail!("바뀐 내용이 너무 큽니다({} MiB까지)", MAX_DIFF_BYTES / 1024 / 1024);
        }
        if !child.wait().await?.success() {
            bail!("사본의 git 명령이 실패했습니다");
        }
        fed?;
        Ok(out)
    };
    tokio::time::timeout(GIT_LIMIT, work).await.context("git이 제한 시간 안에 끝나지 않았습니다")?
}

/// One commit with everything in `copy`, in the new git folder `git_dir`.
pub(super) async fn commit_all(git_dir: &Path, copy: &Path) -> Result<()> {
    git(git_dir, copy, &["init", "-q"], None).await?;
    // Stands above every `.gitattributes` in the copy: none can hide a change from the diff or
    // have git rewrite what is compared.
    fs::create_dir_all(git_dir.join("info"))?;
    fs::write(
        git_dir.join("info").join("attributes"),
        "* !diff !text !eol !filter !ident !working-tree-encoding\n",
    )?;
    git(git_dir, copy, &["add", "--all", "--force", "."], None).await?;
    let commit = [
        "-c", "user.name=teamproxy", "-c", "user.email=teamproxy@localhost", "-c", "commit.gpgSign=false",
        "commit", "-q", "--allow-empty", "--no-verify", "-m", "Start of the task",
    ];
    git(git_dir, copy, &commit, None).await?;
    Ok(())
}

/// What differs from `base` in `copy` now. `git_dir` is a git folder [`commit_all`] made and the
/// task could not write to. Nothing may still be running in the copy.
pub(super) async fn collect(git_dir: &Path, copy: &Path, base: Base) -> Result<Changes> {
    // The task's own git folder has had its use, and must not hide anything.
    let own_git = copy.join(".git");
    match fs::symlink_metadata(&own_git) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(&own_git)?,
        Ok(_) => fs::remove_file(&own_git)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listed = git(git_dir, copy, &["ls-files", "--others", "--exclude-standard", "-z"], None).await?;
    let at = copy.to_path_buf();
    let mut changes = tokio::task::spawn_blocking(move || compare(&at, &base, &listed)).await??;
    if changes.list.is_empty() {
        return Ok(changes);
    }
    let paths = changes.list.iter().flat_map(|c| [c.path.as_bytes(), b"\0"].concat()).collect();
    let add = ["add", "--all", "--force", "--pathspec-from-file=-", "--pathspec-file-nul"];
    git(git_dir, copy, &add, Some(paths)).await?;
    let diff = [
        "diff", "--cached", "--no-ext-diff", "--no-textconv", "--no-renames", "--no-color",
        "--src-prefix=a/", "--dst-prefix=b/",
    ];
    changes.diff = git(git_dir, copy, &diff, None).await?;
    Ok(changes)
}

fn compare(copy: &Path, base: &Base, listed: &[u8]) -> Result<Changes> {
    let mut out = Changes::default();
    for file in &base.files {
        compare_base(copy, file, &mut out).with_context(|| format!("사본을 비교하지 못했습니다: {}", file.path))?;
    }
    let known: BTreeSet<&str> = base.files.iter().map(|f| f.path.as_str()).collect();
    for raw in listed.split(|b| *b == 0).filter(|raw| !raw.is_empty()) {
        // Left out: a name that is not UTF-8, a repository made inside the copy (`name/`).
        let path = std::str::from_utf8(raw).ok().filter(|p| !p.ends_with('/') && !base.is_closed(p));
        let allowed = path.map(|p| check_new_file(p).map(|()| p));
        let path = match allowed {
            Some(Ok(path)) if known.contains(path) => continue,
            Some(Ok(path)) => path,
            Some(Err(Deny::SecretFile)) => {
                out.secret_files += 1;
                continue;
            }
            Some(Err(_)) | None => {
                out.left_out += 1;
                continue;
            }
        };
        let parts: Vec<&str> = path.split('/').collect();
        let Some(file) = teamproxy_platform::open_regular_beneath(copy, &parts)? else {
            out.left_out += 1;
            continue;
        };
        let meta = file.metadata()?;
        // Read here, outside the sandbox, a second name of a file elsewhere would give it away.
        if teamproxy_platform::has_other_names(&meta) {
            out.left_out += 1;
            continue;
        }
        let executable = teamproxy_platform::is_executable(&meta);
        let content = read_new(file, path)?;
        let change = Change {
            path: path.to_string(),
            kind: ChangeKind::Added,
            base_sha256: None,
            new_sha256: Some(sha256(&content)),
            executable,
            executable_changed: executable,
            binary: content.contains(&0),
        };
        out.add(change, Some(content))?;
    }
    Ok(out)
}

fn compare_base(copy: &Path, file: &BaseFile, out: &mut Changes) -> Result<()> {
    let parts = relative_parts(&file.path).map_err(|_| anyhow!("경로가 올바르지 않습니다"))?;
    let unchanged = Change {
        path: file.path.clone(),
        kind: ChangeKind::Modified,
        base_sha256: Some(file.sha256.clone()),
        new_sha256: None,
        executable: file.executable,
        executable_changed: false,
        binary: file.binary,
    };
    match teamproxy_platform::open_regular_beneath(copy, &parts) {
        Ok(Some(mut now)) => {
            let meta = now.metadata()?;
            let executable = teamproxy_platform::is_executable(&meta);
            let mut hash = Sha256::new();
            std::io::copy(&mut now, &mut hash)?;
            let sha = hex::encode(hash.finalize());
            if sha == file.sha256 && executable == file.executable {
                return Ok(());
            }
            if teamproxy_platform::has_other_names(&meta) {
                out.left_out += 1;
                return Ok(());
            }
            now.rewind()?;
            let content = read_new(now, &file.path)?;
            let change = Change {
                new_sha256: Some(sha256(&content)),
                executable,
                executable_changed: executable != file.executable,
                binary: file.binary || content.contains(&0),
                ..unchanged
            };
            out.add(change, Some(content))
        }
        // A link, a folder or something else took its place.
        Ok(None) => {
            out.left_out += 1;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            out.add(Change { kind: ChangeKind::Deleted, ..unchanged }, None)
        }
        Err(e) => Err(e.into()),
    }
}

fn read_new(file: File, path: &str) -> Result<Vec<u8>> {
    let mut content = Vec::new();
    file.take(MAX_NEW_FILE_BYTES + 1).read_to_end(&mut content)?;
    if content.len() as u64 > MAX_NEW_FILE_BYTES {
        bail!("바뀐 파일이 너무 큽니다({} MiB까지): {path}", MAX_NEW_FILE_BYTES / 1024 / 1024);
    }
    Ok(content)
}

/// Copy a folder of plain files and folders (a git folder we just made).
pub(super) fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let into = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &into)?;
        } else {
            fs::copy(entry.path(), into)?;
        }
    }
    Ok(())
}
