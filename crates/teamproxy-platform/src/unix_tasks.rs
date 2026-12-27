//! Ending everything one task started, on Unix. Shared by `linux.rs` and `macos.rs`, which list the
//! processes and look for the marker.

use super::imp;
use std::collections::BTreeSet;
use std::thread;
use std::time::{Duration, Instant};

/// How long processes are ended and looked for again before the ones left are counted.
const LIMIT: Duration = Duration::from_millis(2500);
const PAUSE: Duration = Duration::from_millis(10);
/// Looks in one round that stop newly found processes before all are killed. More only matters to a
/// task that starts processes faster than they are stopped.
const FREEZE_LOOKS: usize = 4;

/// One line of the process list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessRow {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) pgid: u32,
    /// Runs as this process's user.
    pub(crate) own_user: bool,
    /// `false`: a zombie, which only waits for its parent to take note.
    pub(crate) running: bool,
}

/// Unix half of `crate::kill_task_processes`.
///
/// Everything found is stopped (`SIGSTOP`) before anything is killed: a process that still runs
/// while its parent dies could start another one that nothing ties to the task any more.
pub(crate) fn kill_task_processes(root_pid: Option<u32>, marker: (&str, &str)) -> usize {
    let mut task = Task::new(root_pid, marker);
    let deadline = Instant::now() + LIMIT;
    let mut frozen = BTreeSet::new();
    let mut seen_empty = false;
    loop {
        let last = Instant::now() >= deadline;
        let mut left = task.running();
        for _ in 0..FREEZE_LOOKS {
            let new: Vec<u32> = left.iter().flatten().copied().filter(|pid| !frozen.contains(pid)).collect();
            if new.is_empty() {
                break;
            }
            for pid in new {
                signal(pid, libc::SIGSTOP);
                frozen.insert(pid);
            }
            left = task.running();
        }
        match &left {
            // Looked at twice: a process that was just starting can be missed by one look.
            Some(pids) if pids.is_empty() && seen_empty => return 0,
            Some(pids) => {
                seen_empty = pids.is_empty();
                pids.iter().for_each(|&pid| signal(pid, libc::SIGKILL));
            }
            // SAFETY: getpgrp(2) takes nothing and cannot fail.
            None => {
                if let Some(root) = task.root.filter(|&root| i64::from(root) != i64::from(unsafe { libc::getpgrp() })) {
                    imp::kill_process_tree(root);
                }
            }
        }
        if last {
            // What could not be looked at is never called clean.
            return left.map_or(1, |pids| pids.len());
        }
        thread::sleep(PAUSE);
    }
}

fn signal(pid: u32, signal: libc::c_int) {
    // Never 0 (our own group), -1 (everything) or init.
    if let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 1) {
        // SAFETY: kill(2) only takes integers; a positive pid addresses exactly that process.
        unsafe { libc::kill(pid, signal) };
    }
}

struct Task<'a> {
    me: u32,
    root: Option<u32>,
    marker: Option<(&'a str, &'a str)>,
    /// Living processes found by the marker.
    marked: BTreeSet<u32>,
    /// Every process group the task was seen in: it still holds what a member started and left.
    groups: BTreeSet<u32>,
}

impl<'a> Task<'a> {
    fn new(root_pid: Option<u32>, marker: (&'a str, &'a str)) -> Self {
        let root = root_pid.filter(|&pid| pid > 1);
        Self {
            me: std::process::id(),
            root,
            // An empty name or value would fit processes that are none of ours.
            marker: Some(marker).filter(|(key, value)| !key.is_empty() && !value.is_empty()),
            marked: BTreeSet::new(),
            groups: root.into_iter().collect(),
        }
    }

    /// The task's processes that still run. `None`: the process list cannot be read.
    fn running(&mut self) -> Option<Vec<u32>> {
        let table = imp::process_table()?;
        self.marked.retain(|pid| table.iter().any(|row| row.pid == *pid));
        let mut members = self.members(&table)?;
        if let Some((key, value)) = self.marker {
            let others: Vec<u32> = table
                .iter()
                .filter(|row| row.own_user && row.pid > 1 && row.pid != self.me && !members.contains(&row.pid))
                .map(|row| row.pid)
                .collect();
            let marked = imp::marked_processes(&others, key, value)?;
            if !marked.is_empty() {
                self.marked.extend(marked);
                members = self.members(&table)?;
            }
        }
        Some(table.iter().filter(|row| row.running && members.contains(&row.pid)).map(|row| row.pid).collect())
    }

    /// The root, the marked, whatever descends from one of them, and whatever shares a process group
    /// with one — never this process, what it runs under, or its own group. `None`: this very
    /// process is not listed, so the list is not whole.
    fn members(&mut self, table: &[ProcessRow]) -> Option<BTreeSet<u32>> {
        let own = table.iter().find(|row| row.pid == self.me)?;
        let mut spared = BTreeSet::from([0, 1]);
        let mut above = Some(own);
        while let Some(row) = above.filter(|row| spared.insert(row.pid)) {
            above = table.iter().find(|up| up.pid == row.ppid);
        }
        self.groups.retain(|group| *group != own.pgid && !spared.contains(group));
        let mut members = BTreeSet::new();
        loop {
            let before = members.len();
            for row in table.iter().filter(|row| !spared.contains(&row.pid)) {
                if self.root == Some(row.pid)
                    || self.marked.contains(&row.pid)
                    || members.contains(&row.ppid)
                    || self.groups.contains(&row.pgid)
                {
                    members.insert(row.pid);
                    if row.pgid != own.pgid && !spared.contains(&row.pgid) {
                        self.groups.insert(row.pgid);
                    }
                }
            }
            if members.len() == before {
                return Some(members);
            }
        }
    }
}

/// Rows of `ps -o pid= -o ppid= -o pgid= -o uid= -o stat=`. `None` when a line is anything else.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_ps_table(text: &str, own_uid: u32) -> Option<Vec<ProcessRow>> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || fields.next()?.parse::<u32>().ok();
            let (pid, ppid, pgid, uid) = (number()?, number()?, number()?, number()?);
            let running = !fields.next()?.starts_with(['Z', 'X']);
            Some(ProcessRow { pid, ppid, pgid, own_user: uid == own_uid, running })
        })
        .collect()
}

/// Which of `pids` have `key=value` in what `show` prints of them (`ps eww`: arguments, then the
/// environment). The text itself never says whose it is — a value may hold line breaks that look
/// like another process's line — so the processes are halved until one alone still shows it.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn find_marked(
    pids: &[u32],
    key: &str,
    value: &str,
    show: &mut impl FnMut(&[u32]) -> Option<String>,
) -> Option<Vec<u32>> {
    if pids.is_empty() || !shows_marker(&show(pids)?, key, value) {
        return Some(Vec::new());
    }
    if let [pid] = pids {
        return Some(vec![*pid]);
    }
    let (left, right) = pids.split_at(pids.len() / 2);
    let mut found = find_marked(left, key, value, show)?;
    found.extend(find_marked(right, key, value, show)?);
    Some(found)
}

/// `key=value` as a whole entry; `value` may hold spaces.
#[cfg(any(target_os = "macos", test))]
fn shows_marker(text: &str, key: &str, value: &str) -> bool {
    let entry = format!("{key}={value}");
    text.match_indices(&entry).any(|(at, _)| {
        text[..at].chars().next_back().is_none_or(char::is_whitespace)
            && text[at + entry.len()..].chars().next().is_none_or(char::is_whitespace)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use teamproxy_testkit::{wait_until, StandIn};

    const KEY: &str = "TMPDIR";

    /// Not a test of its own: a process in a session of its own that never ends by itself, see
    /// [`teamproxy_testkit::StandIn`].
    #[test]
    fn stand_in_with_a_session_of_its_own() {
        if std::env::args().any(|arg| arg.starts_with("--skip=stand-in:")) {
            // SAFETY: setsid(2) takes nothing; this process does nothing else yet.
            assert_ne!(unsafe { libc::setsid() }, -1);
        }
        StandIn::print_and_wait("");
    }

    /// The stand-in, ended even when the test fails: nothing else reaches a session of its own.
    struct Detached(StandIn);

    impl Detached {
        fn new() -> Self {
            Self(StandIn::new("unix_tasks::tests::stand_in_with_a_session_of_its_own"))
        }
    }

    impl std::ops::Deref for Detached {
        type Target = StandIn;
        fn deref(&self) -> &StandIn {
            &self.0
        }
    }

    impl Drop for Detached {
        fn drop(&mut self) {
            // Its last argument is only its own, and names the file that holds its pid.
            let Some((_, printed)) = self.0.args.last().and_then(|mark| mark.split_once("stand-in:")) else { return };
            let Some(pid) = std::fs::read_to_string(printed).ok().and_then(|pid| pid.parse().ok()) else { return };
            let own = crate::ProcessIdentity { pid, start_token: None, command_contains: self.0.args.last().cloned() };
            let _ = crate::terminate_verified_process_with_grace(&own, Duration::ZERO);
        }
    }

    /// A value no other process has.
    fn unique_value() -> String {
        std::env::temp_dir().join(format!("task-{}", crate::random_hex_suffix())).to_string_lossy().into_owned()
    }

    /// Ends and reaps a child even when the test fails.
    struct Reaped(Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// `script` run by a shell of its own group, `"$@"` being the stand-in's command line.
    fn shell(script: &str, stand_in: &StandIn, value: &str) -> Reaped {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script, "sh"])
            .arg(&stand_in.program)
            .args(&stand_in.args)
            .env(KEY, value)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::configure_isolated_process_group(&mut cmd);
        Reaped(cmd.spawn().unwrap())
    }

    /// The child has a session of its own and none of the environment: only its parent ties it to
    /// the task.
    #[tokio::test]
    async fn a_child_in_its_own_session_without_the_marker_is_ended_with_its_parent() {
        let (inner, value) = (Detached::new(), unique_value());
        let root = shell("/usr/bin/env -i \"$@\" & wait", &inner, &value);
        inner.has_printed().await;
        assert!(crate::is_process_alive(inner.pid()));
        assert_eq!(kill_task_processes(Some(root.0.id()), (KEY, &value)), 0);
        assert!(!crate::is_process_alive(inner.pid()));
        assert!(!crate::is_process_alive(root.0.id()));
    }

    /// Its parent has ended and it left the group: only the marker ties it to the task — with or
    /// without a root to start from. A process of another task stays.
    #[tokio::test]
    async fn an_orphan_is_ended_by_its_marker_and_another_task_is_left_alone() {
        let other_value = unique_value();
        let other = Detached::new();
        let other_shell = shell("\"$@\" & wait", &other, &other_value);
        other.has_printed().await;

        for with_root in [true, false] {
            let (inner, value) = (Detached::new(), unique_value());
            let mut root = shell("\"$@\" & exit 0", &inner, &value);
            inner.has_printed().await;
            // Reaped, so it is gone from the process list; the orphan is what is left.
            wait_until("the parent to end", || root.0.try_wait().unwrap().is_some()).await;
            assert!(crate::is_process_alive(inner.pid()));
            assert_eq!(kill_task_processes(None, (KEY, &format!("{value}-longer"))), 0);
            assert_eq!(kill_task_processes(None, (KEY, "")), 0);
            assert!(crate::is_process_alive(inner.pid()));

            assert_eq!(kill_task_processes(with_root.then(|| root.0.id()), (KEY, &value)), 0);
            assert!(!crate::is_process_alive(inner.pid()));
        }

        assert!(crate::is_process_alive(other.pid()));
        assert!(crate::is_process_alive(other_shell.0.id()));
        assert_eq!(kill_task_processes(Some(other_shell.0.id()), (KEY, &other_value)), 0);
        assert!(!crate::is_process_alive(other.pid()));
    }

    /// `pid ppid pgid` rows, all running as this user.
    fn table(rows: &[(u32, u32, u32)]) -> Vec<ProcessRow> {
        rows.iter().map(|&(pid, ppid, pgid)| ProcessRow { pid, ppid, pgid, own_user: true, running: true }).collect()
    }

    fn task(root: Option<u32>) -> Task<'static> {
        Task { me: 50, ..Task::new(root, (KEY, "/t")) }
    }

    #[test]
    fn descendants_and_group_mates_belong_to_the_task_and_nothing_above_it_does() {
        let rows = table(&[
            (1, 0, 1),
            (40, 1, 40),   // what this process runs under
            (50, 40, 50),  // this process
            (51, 50, 50),  // another child of it, in its group
            (60, 50, 60),  // the task
            (61, 60, 61),  // a child with a group of its own
            (62, 61, 62),
            (63, 1, 61),   // left by a parent that ended, still in the group
            (70, 1, 70),   // somebody else's
        ]);
        let mut t = task(Some(60));
        assert_eq!(t.members(&rows), Some(BTreeSet::from([60, 61, 62, 63])));

        // The parents are gone: what they left is still known by its group.
        let later = table(&[(40, 1, 40), (50, 40, 50), (64, 1, 62), (70, 1, 70)]);
        assert_eq!(t.members(&later), Some(BTreeSet::from([64])));

        // A root this process runs under, its own group, init and 0 are never ended.
        for root in [Some(40), Some(50), Some(1), Some(0), None] {
            assert_eq!(task(root).members(&rows), Some(BTreeSet::new()), "{root:?}");
        }
        // A marked process ends with its descendants, but not the group it shares with this one.
        let mut t = task(None);
        t.marked.insert(51);
        assert_eq!(t.members(&rows), Some(BTreeSet::from([51])));

        // A list without this process is not the whole list.
        assert_eq!(task(Some(60)).members(&rows[..2]), None);
    }

    #[test]
    fn ps_rows_say_who_runs_and_an_unknown_line_makes_the_list_unreadable() {
        let row = |pid, ppid, pgid, own_user, running| ProcessRow { pid, ppid, pgid, own_user, running };
        assert_eq!(
            parse_ps_table("    1     0     1     0 Ss\n  501     1   501   502 S+\n  777   501   501   502 Z\n", 502),
            Some(vec![row(1, 0, 1, false, true), row(501, 1, 501, true, true), row(777, 501, 501, true, false)])
        );
        assert_eq!(parse_ps_table("ps: something went wrong\n", 502), None);
    }

    #[test]
    fn a_marker_is_found_for_the_process_that_really_has_it() {
        // 12 forges the line of 11; 14's value only starts like the marker.
        let shown = |pid: u32| match pid {
            12 => "/bin/x A=\n11 /bin/y TMPDIR=/a b/t B=1",
            14 => "/bin/x TMPDIR=/a b/tt",
            15 => "/bin/x XTMPDIR=/a b/t",
            17 => "/bin/x B=1 TMPDIR=/a b/t",
            _ => "/bin/x TMPDIR=/tmp",
        };
        let mut show = |pids: &[u32]| Some(pids.iter().map(|&pid| shown(pid)).collect::<Vec<_>>().join("\n"));
        let pids: Vec<u32> = (10..20).collect();
        assert_eq!(find_marked(&pids, KEY, "/a b/t", &mut show), Some(vec![12, 17]));
        assert_eq!(find_marked(&pids, KEY, "/none", &mut show), Some(vec![]));
        assert_eq!(find_marked(&pids, KEY, "/a b/t", &mut |_| None), None);
    }
}
