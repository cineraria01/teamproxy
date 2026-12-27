//! Every git command of this feature. In the user's repository only `ls-files` runs; everything
//! else works on a task's copy, with a git folder of our own beside it.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::access::Deny;

/// Most bytes of file list taken from git (about a million paths).
const MAX_LIST_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedKind {
    Regular,
    Symlink,
    Submodule,
}

/// One entry of the index: `/`-separated path from the top of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedFile {
    pub path: String,
    pub kind: TrackedKind,
}

/// Arguments in front of every git call, after the git folder and the work tree (which the
/// repository's own config therefore cannot point elsewhere): nothing it configures is run.
const SAFE_ARGS: &[&str] = &[
    "--no-optional-locks",
    "--literal-pathspecs",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "diff.external=",
    "-c",
    "protocol.allow=never",
];

pub(super) fn git_command(git_dir: &Path, work_tree: &Path) -> Result<Command, Deny> {
    // An absolute path: a `git` lying in the repository itself is never picked up.
    let git = teamproxy_platform::resolve_binary_in_path("git")
        .filter(|p| p.is_absolute())
        .ok_or(Deny::FolderUnavailable)?;
    let mut cmd = Command::new(git);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(work_tree)
        .args(SAFE_ARGS)
        .current_dir(work_tree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    teamproxy_platform::configure_hidden_tokio_command(&mut cmd);
    Ok(cmd)
}

/// Everything git tracks in the repository whose top folder is `root` (a real path). Any other
/// folder is [`Deny::FolderUnavailable`].
pub async fn tracked_files(root: &Path, limit: Duration) -> Result<Vec<TrackedFile>, Deny> {
    let same_place = std::fs::canonicalize(root)
        .is_ok_and(|real| teamproxy_platform::strip_windows_verbatim(&real) == root);
    // A folder, or the file a linked worktree has there.
    let has_git = root
        .join(".git")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() || m.is_file());
    if !same_place || !has_git {
        return Err(Deny::FolderUnavailable);
    }
    let mut child = git_command(&root.join(".git"), root)?
        .args(["ls-files", "--stage", "-z"])
        .spawn()
        .map_err(|_| Deny::FolderUnavailable)?;
    let mut stdout = child.stdout.take().ok_or(Deny::FolderUnavailable)?.take(MAX_LIST_BYTES + 1);
    let listing = async {
        let mut raw = Vec::new();
        stdout.read_to_end(&mut raw).await.map_err(|_| Deny::FolderUnavailable)?;
        if raw.len() as u64 > MAX_LIST_BYTES {
            return Err(Deny::TooLarge);
        }
        match child.wait().await {
            Ok(status) if status.success() => Ok(raw),
            _ => Err(Deny::FolderUnavailable),
        }
    };
    let raw = tokio::time::timeout(limit, listing).await.map_err(|_| Deny::Timeout)??;
    let mut files: Vec<TrackedFile> = raw.split(|b| *b == 0).filter_map(parse_entry).collect();
    // A path in a merge conflict is listed once per side, one after the other. It stays one file,
    // and only a regular one when every side is.
    files.dedup_by(|next, kept| {
        let same = next.path == kept.path;
        if same && next.kind != TrackedKind::Regular {
            kept.kind = next.kind;
        }
        same
    });
    Ok(files)
}

/// `<mode> <object> <stage>\t<path>`; an entry whose path is not UTF-8 cannot be asked for.
fn parse_entry(raw: &[u8]) -> Option<TrackedFile> {
    let (head, path) = std::str::from_utf8(raw).ok()?.split_once('\t')?;
    let kind = match head.split(' ').next()? {
        "100644" | "100755" | "100664" => TrackedKind::Regular,
        "160000" => TrackedKind::Submodule,
        _ => TrackedKind::Symlink,
    };
    Some(TrackedFile { path: path.to_string(), kind })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use teamproxy_testkit::HANG_GUARD;

    fn git(dir: &Path, args: &[&str]) {
        let who = ["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false"];
        let status = std::process::Command::new("git").args(who).args(args).current_dir(dir).status().unwrap();
        assert!(status.success(), "git {args:?}");
    }

    async fn paths(root: &Path) -> Result<Vec<String>, Deny> {
        Ok(tracked_files(root, HANG_GUARD).await?.into_iter().map(|f| f.path).collect())
    }

    #[tokio::test]
    async fn only_the_repository_right_at_the_folder_is_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let base: PathBuf = teamproxy_platform::strip_windows_verbatim(&std::fs::canonicalize(tmp.path()).unwrap());
        let main = base.join("main");
        std::fs::create_dir_all(main.join("sub dir")).unwrap();
        std::fs::write(main.join("sub dir/한글.txt"), "x").unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "one"]);
        assert_eq!(paths(&main).await.unwrap(), ["sub dir/한글.txt"]);

        // A linked worktree is a repository of its own (its `.git` is a file).
        git(&main, &["worktree", "add", "-q", "../linked"]);
        assert_eq!(paths(&base.join("linked")).await.unwrap(), ["sub dir/한글.txt"]);

        // Not a folder inside one, not one spelled another way, not a plain folder.
        assert_eq!(paths(&main.join("sub dir")).await, Err(Deny::FolderUnavailable));
        assert_eq!(paths(&main.join("sub dir/..")).await, Err(Deny::FolderUnavailable));
        assert_eq!(paths(&base).await, Err(Deny::FolderUnavailable));

        // In a merge conflict git keeps up to three entries of a path: still one file here.
        let conflicted = base.join("conflicted");
        std::fs::create_dir_all(&conflicted).unwrap();
        let text = |t: &str| std::fs::write(conflicted.join("a.txt"), t).unwrap();
        git(&conflicted, &["init", "-q", "-b", "one"]);
        text("base\n");
        git(&conflicted, &["add", "."]);
        git(&conflicted, &["commit", "-qm", "base"]);
        git(&conflicted, &["checkout", "-qb", "two"]);
        text("two\n");
        git(&conflicted, &["commit", "-qam", "two"]);
        git(&conflicted, &["checkout", "-q", "one"]);
        text("one\n");
        git(&conflicted, &["commit", "-qam", "one"]);
        let merge = std::process::Command::new("git").args(["merge", "-q", "two"]).current_dir(&conflicted).output();
        assert!(!merge.unwrap().status.success(), "a conflict");
        assert_eq!(paths(&conflicted).await.unwrap(), ["a.txt"]);

        // The repository's config cannot point the listing somewhere else.
        git(&main, &["config", "core.worktree", "/"]);
        assert_eq!(paths(&main).await.unwrap(), ["sub dir/한글.txt"]);
    }
}
