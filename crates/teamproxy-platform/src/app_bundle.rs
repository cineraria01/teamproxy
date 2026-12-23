//! Putting a new macOS app bundle in the place of the installed one. No macOS call in here: the
//! verification and the swap come from `macos.rs`, so the order and the way back are tested on
//! every Unix.

use crate::{parent_dir, self_update_io_error, SelfUpdateError};
use std::fs;
use std::io;
use std::path::Path;

/// The OS actions [`replace_bundle`] orders (the test seam).
pub(crate) struct BundleOps<'a> {
    /// Accept or refuse the copy that is about to go in.
    pub(crate) verify: &'a mut dyn FnMut(&Path) -> Result<(), SelfUpdateError>,
    /// Exchange two folders in one step.
    pub(crate) swap: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
    /// Commit one file or folder to the disk ([`sync_path`]).
    pub(crate) sync: &'a dyn Fn(&Path) -> io::Result<()>,
}

/// Put the bundle at `stage` — a copy next to `current` — in the place of `current`, and delete the
/// old one only once the new one is on the disk, so a power cut at any moment leaves a whole bundle
/// to start: commit the copy → verify it, right before it goes in → swap → commit the folder that
/// names it → delete. A failure before the swap deletes the copy; one after it swaps the old bundle
/// back first.
pub(crate) fn replace_bundle(current: &Path, stage: &Path, ops: BundleOps) -> Result<(), SelfUpdateError> {
    let ready = sync_tree(stage, ops.sync)
        .map_err(|err| self_update_io_error("새 앱을 디스크에 확정", stage, &err))
        .and_then(|()| (ops.verify)(stage))
        .and_then(|()| {
            (ops.swap)(stage, current)
                .map_err(|err| self_update_io_error("앱 번들 원자 교체(renamex_np)", current, &err))
        });
    if let Err(err) = ready {
        let _ = fs::remove_dir_all(stage);
        return Err(err);
    }
    // `stage` now holds the old bundle (a running process keeps its open files).
    let folder = parent_dir(current);
    if let Err(err) = (ops.sync)(&folder) {
        let mut failed = self_update_io_error("앱 교체를 디스크에 확정", &folder, &err);
        match (ops.swap)(stage, current) {
            Ok(()) => {
                let _ = fs::remove_dir_all(stage);
            }
            Err(back) => failed.message.push_str(&format!(
                " 기존 앱을 제자리로 되돌리지도 못했습니다({back}). 기존 앱은 {}에 있습니다.",
                stage.display()
            )),
        }
        return Err(failed);
    }
    let _ = fs::remove_dir_all(stage);
    Ok(())
}

/// Commit every file and folder of `dir`, itself included, a folder after what it holds. A link is
/// part of the folder that holds it: it is never followed.
fn sync_tree(dir: &Path, sync: &dyn Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path(), sync)?;
        } else if kind.is_file() {
            sync(&entry.path())?;
        }
    }
    sync(dir)
}

/// Commit a file, or the list of names a folder holds, to the disk.
pub(crate) fn sync_path(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TempDirGuard, UpdateFailureKind};
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    const GUI: &str = "Contents/MacOS/teamproxy-gui";
    const STAGE: &str = ".TeamProxy.app.stage-1-ab";

    /// An install folder holding `TeamProxy.app` (v1) and its replacement (v2) as the stage.
    struct Scene {
        dir: TempDirGuard,
        current: PathBuf,
        stage: PathBuf,
        /// What ran, in order: `sync <path>`, `verify`, `swap`.
        events: RefCell<Vec<String>>,
    }

    impl Scene {
        fn new(tag: &str) -> Self {
            let name = format!("tp-bundle-{tag}-{}-{}", std::process::id(), crate::random_hex_suffix());
            let dir = TempDirGuard(std::env::temp_dir().join(name));
            let (current, stage) = (dir.0.join("TeamProxy.app"), dir.0.join(STAGE));
            for (bundle, version) in [(&current, "v1"), (&stage, "v2")] {
                fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
                fs::write(bundle.join(GUI), version).unwrap();
                fs::write(bundle.join("Contents/Info.plist"), version).unwrap();
            }
            // Links out of the bundle, one of them to nowhere: what they lead to is not its own.
            fs::write(dir.0.join("outside"), "x").unwrap();
            symlink("../../outside", stage.join("Contents/link")).unwrap();
            symlink("/nonexistent/teamproxy", stage.join("Contents/dangling")).unwrap();
            Self { dir, current, stage, events: RefCell::default() }
        }

        fn log(&self, what: impl Into<String>) {
            self.events.borrow_mut().push(what.into());
        }

        /// Run the replacement; committing the paths `sync_fails` names fails, and so does a second
        /// swap when `stuck`.
        fn replace(&self, sync_fails: impl Fn(&str) -> bool, stuck: bool) -> Result<(), SelfUpdateError> {
            let mut verify = |stage: &Path| {
                assert_eq!(stage, self.stage);
                self.log("verify");
                Ok(())
            };
            let swap = |a: &Path, b: &Path| {
                if stuck && self.events.borrow().iter().any(|e| e == "swap") {
                    return Err(io::Error::other("simulated swap failure"));
                }
                self.log("swap");
                let aside = self.dir.0.join("aside");
                fs::rename(a, &aside)?;
                fs::rename(b, a)?;
                fs::rename(&aside, b)
            };
            let sync = |path: &Path| {
                let rel = path.strip_prefix(&self.dir.0).unwrap().to_string_lossy().into_owned();
                self.log(format!("sync {rel}"));
                assert!(self.stage.exists(), "nothing is deleted before the last commit ({rel:?})");
                if sync_fails(&rel) {
                    return Err(io::Error::other("simulated fsync failure"));
                }
                sync_path(path)
            };
            replace_bundle(&self.current, &self.stage, BundleOps { verify: &mut verify, swap: &swap, sync: &sync })
        }

        fn version(&self, bundle: &Path) -> Option<String> {
            fs::read_to_string(bundle.join(GUI)).ok()
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> =
                fs::read_dir(&self.dir.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    #[test]
    fn a_new_bundle_is_on_the_disk_before_the_old_one_is_deleted() {
        let scene = Scene::new("order");
        scene.replace(|_| false, false).unwrap();
        assert_eq!(scene.version(&scene.current).as_deref(), Some("v2"));
        assert_eq!(scene.names(), ["TeamProxy.app", "outside"], "the old bundle is gone");

        let events = scene.events.borrow();
        let at = |what: String| {
            events.iter().position(|e| *e == what).unwrap_or_else(|| panic!("no {what:?} in {events:?}"))
        };
        // Every file and folder of the copy, a folder after what it holds; verified last, right
        // before it goes in; then the folder that names the bundle.
        let gui = at(format!("sync {STAGE}/{GUI}"));
        let macos = at(format!("sync {STAGE}/Contents/MacOS"));
        let plist = at(format!("sync {STAGE}/Contents/Info.plist"));
        let contents = at(format!("sync {STAGE}/Contents"));
        let bundle = at(format!("sync {STAGE}"));
        assert!(gui < macos && macos < contents && plist < contents && contents < bundle, "{events:?}");
        assert_eq!(events[bundle + 1..], ["verify", "swap", "sync "], "{events:?}");
        assert_eq!(events.len(), 8, "no link is followed: {events:?}");
    }

    #[test]
    fn the_old_bundle_stays_in_place_when_the_new_one_cannot_be_committed() {
        // The copy's own files or folders: nothing was swapped yet. The folder that names the
        // bundle: swapped back.
        let gui = format!("{STAGE}/{GUI}");
        for (fails_at, swaps) in [(gui.as_str(), 0), (STAGE, 0), ("", 2)] {
            let scene = Scene::new("fail");
            let err = scene.replace(|path| path == fails_at, false).unwrap_err();
            assert_eq!(err.kind, UpdateFailureKind::Other);
            assert!(err.message.contains("simulated fsync failure"), "{}", err.message);
            assert_eq!(scene.version(&scene.current).as_deref(), Some("v1"), "{fails_at:?}");
            assert_eq!(scene.names(), ["TeamProxy.app", "outside"], "{fails_at:?}: no copy left behind");
            assert_eq!(scene.events.borrow().iter().filter(|e| *e == "swap").count(), swaps, "{fails_at:?}");
        }
    }

    #[test]
    fn an_old_bundle_that_cannot_go_back_is_kept_and_named() {
        let scene = Scene::new("stuck");
        let err = scene.replace(str::is_empty, true).unwrap_err();
        assert_eq!(scene.version(&scene.stage).as_deref(), Some("v1"), "the old bundle is not deleted");
        assert!(err.message.contains(&*scene.stage.to_string_lossy()), "{}", err.message);
    }
}
