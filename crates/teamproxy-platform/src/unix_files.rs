//! Files below a folder, reached without following a link anywhere: every directory from `/` down is
//! opened relative to the one before it, and the file itself is read, put in place or removed
//! relative to that last open directory — so nothing swapped in after a check is ever gone through.
//! Shared by `linux.rs` and `macos.rs` (they differ only in [`DIR_WALK_FLAGS`]).

use super::imp::DIR_WALK_FLAGS;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, Metadata, Permissions};
use std::io::{Error, ErrorKind, Result, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};

/// Unix half of `crate::open_regular_beneath`.
pub(crate) fn open_beneath_nofollow(root: &Path, rel: &[&str]) -> Result<Option<File>> {
    let open = || {
        let (dir, leaf) = open_parent(root, rel)?;
        open_at(Some(&dir), &leaf, libc::O_RDONLY | libc::O_NONBLOCK, 0)
    };
    match open() {
        Ok(fd) => Ok(Some(File::from(fd))),
        // No OS error at all: refused by our own checks of the path.
        Err(e) if is_link_error(&e) || e.raw_os_error().is_none() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Unix half of `crate::replace_beneath`.
pub(crate) fn replace_beneath(root: &Path, rel: &[&str], content: &[u8], executable: bool) -> Result<()> {
    let replace = || {
        let (dir, leaf) = open_parent(root, rel)?;
        let folder = open_for_sync(&dir)?;
        let mode = regular_file_mode(&dir, &leaf)?;
        let mut temp = TempFile::create(&dir, 0o600)?;
        temp.file.write_all(content)?;
        temp.file.set_permissions(Permissions::from_mode(replaced_mode(mode, executable)))?;
        temp.file.sync_all()?;
        // SAFETY: both names are NUL-terminated and `dir` is open for the whole call.
        check(unsafe { libc::renameat(dir.as_raw_fd(), temp.name.as_ptr(), dir.as_raw_fd(), leaf.as_ptr()) })?;
        sync_folder(&folder)
    };
    replace().map_err(link_is_invalid)
}

/// Unix half of `crate::create_beneath`.
pub(crate) fn create_beneath(root: &Path, rel: &[&str], content: &[u8], executable: bool) -> Result<Vec<String>> {
    let create = || {
        let (leaf, parents) = split_plain(rel)?;
        let mut dir = open_root(root)?;
        // Declared before the temp file, so dropped after it: a folder is empty when it is removed.
        let mut made = MadeDirs::default();
        for (depth, name) in parents.iter().enumerate() {
            let name = CString::new(*name)?;
            let next = match open_at(Some(&dir), &name, DIR_WALK_FLAGS, 0) {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    made.make(&dir, &name, parents[..=depth].join("/"))?;
                    open_at(Some(&dir), &name, DIR_WALK_FLAGS, 0)?
                }
                other => other?,
            };
            dir = next;
        }
        let folder = open_for_sync(&dir)?;
        let mut temp = TempFile::create(&dir, if executable { 0o777 } else { 0o666 })?;
        temp.file.write_all(content)?;
        temp.file.sync_all()?;
        // A second name for the finished file: fails with `EEXIST` whatever is there, a dangling
        // link included, where a rename would overwrite it.
        // SAFETY: both names are NUL-terminated and `dir` is open for the whole call.
        check(unsafe { libc::linkat(dir.as_raw_fd(), temp.name.as_ptr(), dir.as_raw_fd(), leaf.as_ptr(), 0) })?;
        drop(temp);
        if let Err(e) = sync_folder(&folder) {
            let _ = unlink_at(&dir, &leaf, 0);
            return Err(e);
        }
        Ok(made.keep())
    };
    create().map_err(link_is_invalid)
}

/// Unix half of `crate::remove_beneath`.
pub(crate) fn remove_beneath(root: &Path, rel: &[&str]) -> Result<()> {
    let remove = || {
        let (dir, leaf) = open_parent(root, rel)?;
        let folder = open_for_sync(&dir)?;
        regular_file_mode(&dir, &leaf)?;
        unlink_at(&dir, &leaf, 0)?;
        sync_folder(&folder)
    };
    remove().map_err(link_is_invalid)
}

/// Unix half of `crate::remove_empty_dir_beneath`.
pub(crate) fn remove_empty_dir_beneath(root: &Path, rel: &[&str]) -> Result<()> {
    let remove = || {
        let (dir, leaf) = open_parent(root, rel)?;
        let folder = open_for_sync(&dir)?;
        unlink_at(&dir, &leaf, libc::AT_REMOVEDIR)?;
        sync_folder(&folder)
    };
    remove().map_err(link_is_invalid)
}

/// The owner's bit decides, as it does for git.
pub(crate) fn is_executable(meta: &Metadata) -> bool {
    meta.permissions().mode() & 0o100 != 0
}

pub(crate) fn has_other_names(meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() != 1
}

pub(crate) fn available_disk_bytes(path: &Path) -> Option<u64> {
    // The fields are 32 or 64 bits wide, depending on the OS.
    fn wide(n: impl Into<u64>) -> u64 {
        n.into()
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated and `stat` is large enough; it is read only after success.
    let stat = unsafe {
        check(libc::statvfs(path.as_ptr(), stat.as_mut_ptr())).ok()?;
        stat.assume_init()
    };
    wide(stat.f_bavail).checked_mul(wide(stat.f_frsize))
}

/// Mode of a file whose content is replaced: that of the old one, with the execute bits changed only
/// when the file was not already what `executable` asks for. Set-user/group-ID bits are never
/// carried over to other content.
fn replaced_mode(old: u32, executable: bool) -> u32 {
    let old = old & 0o777;
    match (executable, old & 0o100 != 0) {
        (true, true) => old,
        // Only who may read it may run it.
        (true, false) => old | ((old & 0o444) >> 2),
        (false, _) => old & !0o111,
    }
}

fn check(result: libc::c_int) -> Result<()> {
    if result < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// What opening a link with `O_NOFOLLOW` answers.
fn is_link_error(e: &Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

fn link_is_invalid(e: Error) -> Error {
    if is_link_error(&e) {
        return Error::new(ErrorKind::InvalidInput, format!("a link or a file where a folder was expected: {e}"));
    }
    e
}

fn open_at(dir: Option<&OwnedFd>, name: &CStr, flags: libc::c_int, mode: libc::c_uint) -> Result<OwnedFd> {
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: `name` is a NUL-terminated string that outlives the call and `at` is an open
    // directory (or AT_FDCWD); a non-negative result is a descriptor only this owns.
    unsafe {
        let fd = libc::openat(at, name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode);
        check(fd)?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn unlink_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int) -> Result<()> {
    // SAFETY: `name` is NUL-terminated and `dir` is open for the whole call.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
}

/// Open `root`, an absolute path with no link in it.
fn open_root(root: &Path) -> Result<OwnedFd> {
    let mut parts = root.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid("the folder is not an absolute path"));
    }
    let mut dir = open_at(None, c"/", DIR_WALK_FLAGS, 0)?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(invalid("the folder is not a plain path"));
        };
        dir = open_at(Some(&dir), &CString::new(OsStr::as_bytes(name))?, DIR_WALK_FLAGS, 0)?;
    }
    Ok(dir)
}

fn split_plain<'a>(rel: &'a [&'a str]) -> Result<(CString, &'a [&'a str])> {
    match rel.split_last() {
        Some((leaf, parents)) if crate::are_plain_names(rel) => Ok((CString::new(*leaf)?, parents)),
        _ => Err(invalid("not a plain relative path")),
    }
}

/// The open directory that holds `rel`, and the last name of it.
fn open_parent(root: &Path, rel: &[&str]) -> Result<(OwnedFd, CString)> {
    let (leaf, parents) = split_plain(rel)?;
    let mut dir = open_root(root)?;
    for name in parents {
        dir = open_at(Some(&dir), &CString::new(*name)?, DIR_WALK_FLAGS, 0)?;
    }
    Ok((dir, leaf))
}

/// A handle that can commit the names `dir` holds; opened before anything is changed, so a folder
/// that cannot be committed is left as it was.
fn open_for_sync(dir: &OwnedFd) -> Result<File> {
    open_at(Some(dir), c".", libc::O_RDONLY | libc::O_DIRECTORY, 0).map(File::from)
}

fn sync_folder(folder: &File) -> Result<()> {
    match folder.sync_all() {
        // A file system that has no such thing as committing a folder.
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        other => other,
    }
}

/// Permission bits of the regular file `name`; anything else there is refused.
fn regular_file_mode(dir: &OwnedFd, name: &CStr) -> Result<u32> {
    // `mode_t` is 16 or 32 bits wide, depending on the OS.
    fn wide(n: impl Into<u32>) -> u32 {
        n.into()
    }
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated, `dir` is open and `stat` is large enough; it is read only
    // after success.
    let stat = unsafe {
        check(libc::fstatat(dir.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW))?;
        stat.assume_init()
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(invalid("not a regular file"));
    }
    Ok(wide(stat.st_mode) & 0o7777)
}

/// A fresh file in `dir` under a name nobody can guess, whose name is gone when this is dropped
/// (after a rename there is nothing left under it).
struct TempFile<'a> {
    dir: &'a OwnedFd,
    name: CString,
    file: File,
}

impl<'a> TempFile<'a> {
    fn create(dir: &'a OwnedFd, mode: libc::c_uint) -> Result<Self> {
        let name = CString::new(format!(".teamproxy-{}{}.tmp", crate::random_hex_suffix(), crate::random_hex_suffix()))?;
        let file = File::from(open_at(Some(dir), &name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode)?);
        Ok(Self { dir, name, file })
    }
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        let _ = unlink_at(self.dir, &self.name, 0);
    }
}

/// The folders made on the way to a new file, taken away again (innermost first, only while empty)
/// unless they are [kept](Self::keep).
#[derive(Default)]
struct MadeDirs(Vec<(OwnedFd, CString, String)>);

impl MadeDirs {
    fn make(&mut self, dir: &OwnedFd, name: &CStr, rel: String) -> Result<()> {
        let folder = open_for_sync(dir)?;
        let parent = dir.try_clone()?;
        // SAFETY: `name` is NUL-terminated and `dir` is open for the whole call.
        match check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) }) {
            // Somebody else made it just now: not ours to take away.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(()),
            other => other?,
        }
        self.0.push((parent, name.to_owned(), rel));
        sync_folder(&folder)
    }

    fn keep(mut self) -> Vec<String> {
        std::mem::take(&mut self.0).into_iter().map(|(_, _, rel)| rel).collect()
    }
}

impl Drop for MadeDirs {
    fn drop(&mut self) {
        for (parent, name, _) in self.0.iter().rev() {
            let _ = unlink_at(parent, name, libc::AT_REMOVEDIR);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDirGuard;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// `root/` to write in and `outside/` that no call may touch, both holding `file` and `sub/file`.
    struct Scene {
        base: PathBuf,
        root: PathBuf,
        _guard: TempDirGuard,
    }

    impl Scene {
        fn new() -> Self {
            let made = crate::create_unique_private_dir(&std::env::temp_dir(), "tp-files-").unwrap();
            let base = fs::canonicalize(&made).unwrap();
            for dir in ["root", "outside"] {
                fs::create_dir_all(base.join(dir).join("sub")).unwrap();
                fs::write(base.join(dir).join("file"), dir).unwrap();
                fs::write(base.join(dir).join("sub/file"), dir).unwrap();
            }
            Self { root: base.join("root"), base, _guard: TempDirGuard(made) }
        }

        fn link(&self, target: &str, at: &str) {
            symlink(target, self.root.join(at)).unwrap();
        }

        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.root.join(rel)).unwrap()
        }

        fn set_mode(&self, rel: &str, mode: u32) {
            fs::set_permissions(self.root.join(rel), Permissions::from_mode(mode)).unwrap();
        }

        fn mode(&self, rel: &str) -> u32 {
            fs::symlink_metadata(self.root.join(rel)).unwrap().permissions().mode() & 0o7777
        }

        /// Every path below `dir`, links not followed, sorted.
        fn tree(&self, dir: &str) -> Vec<String> {
            fn walk(at: &Path, base: &Path, out: &mut Vec<String>) {
                for entry in fs::read_dir(at).unwrap() {
                    let entry = entry.unwrap();
                    out.push(entry.path().strip_prefix(base).unwrap().to_string_lossy().into_owned());
                    if entry.file_type().unwrap().is_dir() {
                        walk(&entry.path(), base, out);
                    }
                }
            }
            let base = self.base.join(dir);
            let mut out = Vec::new();
            walk(&base, &base, &mut out);
            out.sort();
            out
        }

        fn assert_outside_untouched(&self) {
            assert_eq!(self.tree("outside"), ["file", "sub", "sub/file"]);
            for rel in ["file", "sub/file"] {
                assert_eq!(fs::read_to_string(self.base.join("outside").join(rel)).unwrap(), "outside");
            }
        }
    }

    fn kind<T: std::fmt::Debug>(result: Result<T>) -> ErrorKind {
        result.unwrap_err().kind()
    }

    #[test]
    fn a_file_is_replaced_created_and_removed() {
        let s = Scene::new();
        replace_beneath(&s.root, &["sub", "file"], b"new", false).unwrap();
        assert_eq!(s.read("sub/file"), "new");
        assert_eq!(create_beneath(&s.root, &["sub", "more"], b"more", false).unwrap(), Vec::<String>::new());
        assert_eq!(s.read("sub/more"), "more");
        remove_beneath(&s.root, &["sub", "file"]).unwrap();
        // Nothing but what was asked for: no temporary file is left.
        assert_eq!(s.tree("root"), ["file", "sub", "sub/more"]);

        assert_eq!(kind(replace_beneath(&s.root, &["sub", "none"], b"x", false)), ErrorKind::NotFound);
        assert_eq!(kind(remove_beneath(&s.root, &["none", "file"])), ErrorKind::NotFound);
        assert_eq!(s.tree("root"), ["file", "sub", "sub/more"]);
    }

    /// The other name of the old file keeps the old content: it is replaced, never written into.
    #[test]
    fn replacing_never_writes_into_the_old_file() {
        let s = Scene::new();
        fs::hard_link(s.base.join("outside/file"), s.root.join("twin")).unwrap();
        replace_beneath(&s.root, &["twin"], b"new", false).unwrap();
        assert_eq!(s.read("twin"), "new");
        s.assert_outside_untouched();
    }

    #[test]
    fn created_folders_are_named_from_the_outside_in_and_removed_again() {
        let s = Scene::new();
        let made = create_beneath(&s.root, &["sub", "a", "b", "new"], b"x", false).unwrap();
        assert_eq!(made, ["sub/a", "sub/a/b"]);
        assert_eq!(s.read("sub/a/b/new"), "x");

        assert_eq!(kind(remove_empty_dir_beneath(&s.root, &["sub", "a", "b"])), ErrorKind::DirectoryNotEmpty);
        remove_beneath(&s.root, &["sub", "a", "b", "new"]).unwrap();
        for dir in made.iter().rev() {
            remove_empty_dir_beneath(&s.root, &dir.split('/').collect::<Vec<_>>()).unwrap();
        }
        assert_eq!(s.tree("root"), ["file", "sub", "sub/file"]);
    }

    /// A folder made on the way does not stay when the file cannot be written.
    #[test]
    fn a_failed_create_takes_its_folders_away() {
        let s = Scene::new();
        let too_long = "n".repeat(300);
        assert!(create_beneath(&s.root, &["sub", "a", "b", &too_long], b"x", false).is_err());
        assert!(create_beneath(&s.root, &["sub", "a", &too_long, "file"], b"x", false).is_err());
        assert_eq!(s.tree("root"), ["file", "sub", "sub/file"]);
    }

    #[test]
    fn nothing_that_exists_is_overwritten_by_a_create() {
        let s = Scene::new();
        s.link("../outside/file", "link");
        s.link("../outside/none", "dangling");
        for name in ["file", "sub", "link", "dangling"] {
            assert_eq!(kind(create_beneath(&s.root, &[name], b"x", false)), ErrorKind::AlreadyExists, "{name}");
        }
        assert_eq!(s.read("file"), "root");
        assert_eq!(s.tree("root"), ["dangling", "file", "link", "sub", "sub/file"]);
        s.assert_outside_untouched();
    }

    #[test]
    fn no_link_on_the_way_is_followed() {
        let s = Scene::new();
        // `sub` was a folder when the change was made and is a link out of the root now.
        fs::rename(s.root.join("sub"), s.base.join("moved")).unwrap();
        s.link("../outside/sub", "sub");
        s.link("..", "up");
        symlink("root", s.base.join("alias")).unwrap();
        let alias = s.base.join("alias");
        for (root, rel) in [
            (&s.root, &["sub", "file"][..]),
            (&s.root, &["up", "outside", "file"]),
            (&s.root, &["file", "below"]),
            (&alias, &["file"]),
        ] {
            assert_eq!(kind(replace_beneath(root, rel, b"x", false)), ErrorKind::InvalidInput, "{rel:?}");
            assert_eq!(kind(remove_beneath(root, rel)), ErrorKind::InvalidInput, "{rel:?}");
            assert_eq!(kind(remove_empty_dir_beneath(root, rel)), ErrorKind::InvalidInput, "{rel:?}");
        }
        for (root, rel) in [
            (&s.root, &["sub", "new"][..]),
            (&s.root, &["sub", "deep", "new"]),
            (&s.root, &["up", "outside", "new"]),
            (&s.root, &["file", "new"]),
            (&alias, &["new"]),
        ] {
            assert_eq!(kind(create_beneath(root, rel, b"x", false)), ErrorKind::InvalidInput, "{rel:?}");
        }
        assert_eq!(s.tree("root"), ["file", "sub", "up"]);
        assert_eq!(s.read("file"), "root");
        s.assert_outside_untouched();
    }

    /// The folder is swapped for a link and back all the while: a write goes to the folder or
    /// nowhere.
    #[test]
    fn a_folder_swapped_for_a_link_during_a_write_never_leads_out() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let s = Scene::new();
        let done = AtomicBool::new(false);
        let (sub, held) = (s.root.join("sub"), s.root.join("held"));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    fs::rename(&sub, &held).unwrap();
                    symlink("../outside/sub", &sub).unwrap();
                    fs::remove_file(&sub).unwrap();
                    fs::rename(&held, &sub).unwrap();
                }
            });
            for _ in 0..200 {
                let _ = replace_beneath(&s.root, &["sub", "file"], b"new", false);
            }
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(s.tree("root"), ["file", "sub", "sub/file"]);
        s.assert_outside_untouched();
    }

    #[test]
    fn only_a_regular_file_is_replaced_or_removed() {
        let s = Scene::new();
        s.link("../outside/file", "link");
        s.link("../outside/none", "dangling");
        for name in ["link", "dangling", "sub"] {
            assert_eq!(kind(replace_beneath(&s.root, &[name], b"x", false)), ErrorKind::InvalidInput, "{name}");
            assert_eq!(kind(remove_beneath(&s.root, &[name])), ErrorKind::InvalidInput, "{name}");
        }
        for name in ["link", "file"] {
            assert_eq!(kind(remove_empty_dir_beneath(&s.root, &[name])), ErrorKind::InvalidInput, "{name}");
        }
        assert_eq!(s.tree("root"), ["dangling", "file", "link", "sub", "sub/file"]);
        s.assert_outside_untouched();
    }

    #[test]
    fn names_that_are_not_plain_are_refused() {
        let s = Scene::new();
        let relative = PathBuf::from("root");
        let dotted = s.root.join("..").join("root");
        for (root, rel) in [
            (&s.root, &[][..]),
            (&s.root, &["..", "outside", "file"]),
            (&s.root, &["sub", ".", "file"]),
            (&s.root, &["sub/file"]),
            (&s.root, &["sub\\file"]),
            (&s.root, &["file\0"]),
            (&s.root, &["", "file"]),
            (&relative, &["file"]),
            (&dotted, &["file"]),
        ] {
            assert_eq!(kind(replace_beneath(root, rel, b"x", false)), ErrorKind::InvalidInput, "{rel:?}");
            assert_eq!(kind(create_beneath(root, rel, b"x", false)), ErrorKind::InvalidInput, "{rel:?}");
            assert_eq!(kind(remove_beneath(root, rel)), ErrorKind::InvalidInput, "{rel:?}");
            assert_eq!(kind(remove_empty_dir_beneath(root, rel)), ErrorKind::InvalidInput, "{rel:?}");
            assert!(open_beneath_nofollow(root, rel).unwrap().is_none(), "{rel:?}");
        }
        assert_eq!(s.tree("root"), ["file", "sub", "sub/file"]);
        s.assert_outside_untouched();
    }

    #[test]
    fn only_the_execute_bits_change() {
        let s = Scene::new();
        for (old, executable, new) in [
            (0o640, true, 0o750),
            (0o644, true, 0o755),
            (0o600, true, 0o700),
            (0o744, true, 0o744),
            (0o755, false, 0o644),
            (0o444, false, 0o444),
            (0o4755, true, 0o755),
        ] {
            s.set_mode("file", old);
            replace_beneath(&s.root, &["file"], b"x", executable).unwrap();
            assert_eq!(s.mode("file"), new, "{old:o} executable={executable}");
            assert_eq!(is_executable(&fs::metadata(s.root.join("file")).unwrap()), executable);
        }

        // A new file has what a file made the ordinary way has here (the umask).
        fs::File::create(s.root.join("ordinary")).unwrap();
        let ordinary = s.mode("ordinary");
        create_beneath(&s.root, &["plain"], b"x", false).unwrap();
        create_beneath(&s.root, &["program"], b"x", true).unwrap();
        assert_eq!(s.mode("plain"), ordinary);
        assert_eq!(s.mode("program") & 0o666, ordinary);
        assert!(is_executable(&fs::metadata(s.root.join("program")).unwrap()));
        assert!(!is_executable(&fs::metadata(s.root.join("plain")).unwrap()));
    }

    #[test]
    fn free_disk_space_is_known_only_for_a_path_that_exists() {
        let s = Scene::new();
        assert!(available_disk_bytes(&s.root).unwrap() > 0);
        assert_eq!(available_disk_bytes(&s.root.join("none")), None);
    }
}
