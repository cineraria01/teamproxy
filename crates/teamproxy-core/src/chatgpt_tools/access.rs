//! What ChatGPT may read, and every reason a call is refused. This is the only place with these
//! rules: allowed folder → plain relative path → not a secret → tracked by git as a regular file →
//! no link anywhere on the way to it.

use std::fs::File;
use std::path::Path;

use super::git::{TrackedFile, TrackedKind};

/// File and folder names that are never shown, even when git tracks them. `*` stands for any
/// text; every part of a path is checked, ignoring case.
const SECRET_NAMES: &[&str] = &[
    ".env*",
    "*.env",
    ".dev.vars*",
    "secrets.*",
    ".secrets*",
    "*.pem",
    "*.key",
    "*.p8",
    "*.p12",
    "*.pfx",
    "*.jks",
    "*.keystore",
    "*.ppk",
    "*.kdbx",
    "*.mobileprovision",
    "*.tfstate*",
    "*.tfvars",
    "id_*",
    "credentials*",
    ".credentials*",
    "client_secret*",
    "service-account*.json",
    "service_account*.json",
    "auth.json",
    "team*.json",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".htpasswd",
    ".pgpass",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
];

/// Why a call was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deny {
    Off,
    ConfigUnreadable,
    NoIdentity,
    IdentityConflict,
    NoOwner,
    NotOwner,
    OwnerUnreadable,
    UnknownTool,
    BadArguments,
    UnknownProject,
    FolderUnavailable,
    AbsolutePath,
    ParentPath,
    BadPath,
    GitInternal,
    SecretFile,
    NotTracked,
    Submodule,
    Link,
    Unreadable,
    TooLarge,
    Binary,
    Timeout,
    LogFailed,
    TasksOff,
    UnknownTask,
    TaskBusy,
    DiskLow,
    ServerStopping,
    TaskFailed,
}

impl Deny {
    const ALL: [Self; 30] = [
        Self::Off,
        Self::ConfigUnreadable,
        Self::NoIdentity,
        Self::IdentityConflict,
        Self::NoOwner,
        Self::NotOwner,
        Self::OwnerUnreadable,
        Self::UnknownTool,
        Self::BadArguments,
        Self::UnknownProject,
        Self::FolderUnavailable,
        Self::AbsolutePath,
        Self::ParentPath,
        Self::BadPath,
        Self::GitInternal,
        Self::SecretFile,
        Self::NotTracked,
        Self::Submodule,
        Self::Link,
        Self::Unreadable,
        Self::TooLarge,
        Self::Binary,
        Self::Timeout,
        Self::LogFailed,
        Self::TasksOff,
        Self::UnknownTask,
        Self::TaskBusy,
        Self::DiskLow,
        Self::ServerStopping,
        Self::TaskFailed,
    ];

    /// The reason behind a [`Deny::code`] read back from the access log.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.code() == code)
    }

    /// The reason as the access log keeps it.
    pub fn code(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::ConfigUnreadable => "config_unreadable",
            Self::NoIdentity => "no_identity",
            Self::IdentityConflict => "identity_conflict",
            Self::NoOwner => "no_owner",
            Self::NotOwner => "not_owner",
            Self::OwnerUnreadable => "owner_unreadable",
            Self::UnknownTool => "unknown_tool",
            Self::BadArguments => "bad_arguments",
            Self::UnknownProject => "unknown_project",
            Self::FolderUnavailable => "folder_unavailable",
            Self::AbsolutePath => "absolute_path",
            Self::ParentPath => "parent_path",
            Self::BadPath => "bad_path",
            Self::GitInternal => "git_internal",
            Self::SecretFile => "secret_file",
            Self::NotTracked => "not_tracked",
            Self::Submodule => "submodule",
            Self::Link => "link",
            Self::Unreadable => "unreadable",
            Self::TooLarge => "too_large",
            Self::Binary => "binary",
            Self::Timeout => "timeout",
            Self::LogFailed => "log_failed",
            Self::TasksOff => "tasks_off",
            Self::UnknownTask => "unknown_task",
            Self::TaskBusy => "task_busy",
            Self::DiskLow => "disk_low",
            Self::ServerStopping => "server_stopping",
            Self::TaskFailed => "task_failed",
        }
    }

    /// The reason as ChatGPT (and through it the user) reads it. Never names a path on disk.
    pub fn message(self) -> &'static str {
        match self {
            Self::Off => "컴퓨터 보기 도구가 꺼져 있습니다. 사용자가 컴퓨터에서 `teamproxy chatgpt-tools on`으로 켜야 합니다.",
            Self::ConfigUnreadable => "컴퓨터의 도구 설정을 읽지 못해 거절했습니다. 사용자가 `teamproxy chatgpt-tools status`로 확인해야 합니다.",
            Self::NoIdentity => "ChatGPT가 계정 식별자를 보내지 않아 거절했습니다.",
            Self::IdentityConflict => "ChatGPT 계정 식별자가 서로 달라 거절했습니다.",
            Self::NoOwner => "연결된 ChatGPT 계정이 없습니다. 사용자가 컴퓨터에서 `teamproxy chatgpt-tools pair`를 실행한 뒤 5분 안에 다시 불러야 합니다.",
            Self::NotOwner => "연결된 ChatGPT 계정이 아니라 거절했습니다.",
            Self::OwnerUnreadable => "연결된 계정을 확인하지 못해 거절했습니다. 사용자가 `teamproxy chatgpt-tools status`로 확인해야 합니다.",
            Self::UnknownTool => "없는 도구입니다.",
            Self::BadArguments => "인자가 올바르지 않습니다. 도구 설명의 형식과 범위를 따르세요.",
            Self::UnknownProject => "허용한 프로젝트가 아닙니다. `projects`로 이름을 확인하세요.",
            Self::FolderUnavailable => "이 프로젝트 폴더를 지금 읽을 수 없습니다(옮겼거나 git 저장소가 아님).",
            Self::AbsolutePath => "절대 경로는 받지 않습니다. 저장소 기준 상대 경로를 쓰세요.",
            Self::ParentPath => "`..`이 든 경로는 받지 않습니다.",
            Self::BadPath => "경로 형식이 올바르지 않습니다. `/`로 나눈 상대 경로를 쓰세요.",
            Self::GitInternal => "git 내부 파일은 보여 주지 않습니다.",
            Self::SecretFile => "비밀이 들었을 수 있는 이름이라 보여 주지 않습니다.",
            Self::NotTracked => "git이 추적하는 파일이 아닙니다.",
            Self::Submodule => "하위 모듈 안은 보여 주지 않습니다.",
            Self::Link => "심볼릭 링크이거나 일반 파일이 아니라 보여 주지 않습니다.",
            Self::Unreadable => "파일을 읽지 못했습니다.",
            Self::TooLarge => "파일이 너무 큽니다(10 MiB까지).",
            Self::Binary => "글 파일이 아닙니다.",
            Self::Timeout => "제한 시간 안에 끝내지 못했습니다. 범위를 좁혀 다시 해 보세요.",
            Self::LogFailed => "접근 기록을 남기지 못해 거절했습니다.",
            Self::TasksOff => "일 맡기기가 꺼져 있습니다. 사용자가 컴퓨터에서 `teamproxy chatgpt-tools tasks on`으로 켜야 합니다.",
            Self::UnknownTask => "없는 작업입니다. `task_status`를 인자 없이 불러 목록을 확인하세요.",
            Self::TaskBusy => "다른 작업이 도는 중이라 시작하지 않았습니다. 끝나기를 기다리거나 취소한 뒤 다시 맡기세요.",
            Self::DiskLow => "컴퓨터의 디스크 여유가 모자라거나 확인되지 않아 시작하지 않았습니다.",
            Self::ServerStopping => "컴퓨터의 서버가 다시 시작하는 중이라 시작하지 않았습니다. 잠시 뒤 다시 맡기세요.",
            Self::TaskFailed => "작업을 시작하지 못했습니다. 사용자가 컴퓨터에서 확인해야 합니다.",
        }
    }
}

fn name_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

/// Whether any part of the relative path has a name from [`SECRET_NAMES`].
pub fn is_secret_path(path: &str) -> bool {
    path.split('/').any(|name| {
        let name = name.to_lowercase();
        SECRET_NAMES.iter().any(|p| name_matches(p, &name))
    })
}

/// The parts of a plain relative path (`src/main.rs`), or why it is not one.
pub fn relative_parts(path: &str) -> Result<Vec<&str>, Deny> {
    let drive = path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic();
    if path.starts_with(['/', '\\', '~']) || drive {
        return Err(Deny::AbsolutePath);
    }
    if path.split(['/', '\\']).any(|p| p == "..") {
        return Err(Deny::ParentPath);
    }
    if path.is_empty() || path.len() > 4096 || path.contains('\\') || path.chars().any(char::is_control) {
        return Err(Deny::BadPath);
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.iter().any(|p| p.is_empty() || *p == ".") {
        return Err(Deny::BadPath);
    }
    if parts.iter().any(|p| p.eq_ignore_ascii_case(".git")) {
        return Err(Deny::GitInternal);
    }
    Ok(parts)
}

/// Characters that show nothing themselves but change how the text around them is read: marks that
/// reorder it, joiners, tags.
pub(super) fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}'
    )
}

/// May a task add a file at this path? A name that looks like a secret is [`Deny::SecretFile`].
/// One with invisible characters is refused too: some file systems read `.g<U+200C>it` as `.git`.
pub fn check_new_file(path: &str) -> Result<(), Deny> {
    relative_parts(path)?;
    if path.contains(is_invisible) {
        return Err(Deny::BadPath);
    }
    if is_secret_path(path) {
        return Err(Deny::SecretFile);
    }
    Ok(())
}

/// Open a file git tracks in the allowed folder `root`, after every rule above. The opened handle
/// is what was checked: a file or folder swapped for a link meanwhile is refused.
pub fn open_tracked(root: &Path, file: &TrackedFile) -> Result<File, Deny> {
    let parts = relative_parts(&file.path)?;
    if is_secret_path(&file.path) {
        return Err(Deny::SecretFile);
    }
    match file.kind {
        TrackedKind::Regular => {}
        TrackedKind::Submodule => return Err(Deny::Submodule),
        TrackedKind::Symlink => return Err(Deny::Link),
    }
    match teamproxy_platform::open_regular_beneath(root, &parts) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(Deny::Link),
        Err(_) => Err(Deny::Unreadable),
    }
}

/// [`open_tracked`] for a path a caller sent: it must be one of `tracked`, spelled the same.
pub fn open_allowed(root: &Path, tracked: &[TrackedFile], path: &str) -> Result<File, Deny> {
    relative_parts(path)?;
    if is_secret_path(path) {
        return Err(Deny::SecretFile);
    }
    if let Some(file) = tracked.iter().find(|f| f.path == path) {
        return open_tracked(root, file);
    }
    let in_submodule = tracked.iter().any(|f| {
        f.kind == TrackedKind::Submodule
            && path.strip_prefix(f.path.as_str()).is_some_and(|rest| rest.starts_with('/'))
    });
    Err(if in_submodule { Deny::Submodule } else { Deny::NotTracked })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_relative_paths_pass() {
        assert_eq!(relative_parts("src/한글 이름.rs"), Ok(vec!["src", "한글 이름.rs"]));
        for (path, why) in [
            ("/etc/passwd", Deny::AbsolutePath),
            ("~/.ssh/id_rsa", Deny::AbsolutePath),
            ("C:/Windows/x", Deny::AbsolutePath),
            ("c:x", Deny::AbsolutePath),
            ("\\\\server\\share", Deny::AbsolutePath),
            ("../x", Deny::ParentPath),
            ("src/../../x", Deny::ParentPath),
            ("src\\..\\x", Deny::ParentPath),
            ("", Deny::BadPath),
            ("./x", Deny::BadPath),
            ("src//x", Deny::BadPath),
            ("src/", Deny::BadPath),
            ("src\\x", Deny::BadPath),
            ("a\0b", Deny::BadPath),
            (".git/config", Deny::GitInternal),
            ("sub/.GIT/config", Deny::GitInternal),
        ] {
            assert_eq!(relative_parts(path), Err(why), "{path:?}");
        }
    }

    #[test]
    fn a_new_file_never_gets_a_secret_or_disguised_name() {
        assert_eq!(check_new_file("src/새 파일.rs"), Ok(()));
        assert_eq!(check_new_file("a/.env"), Err(Deny::SecretFile));
        assert_eq!(check_new_file(".git/hooks/pre-commit"), Err(Deny::GitInternal));
        assert_eq!(check_new_file(".g\u{200c}it/hooks/pre-commit"), Err(Deny::BadPath));
        assert_eq!(check_new_file("../x"), Err(Deny::ParentPath));
    }

    #[test]
    fn secret_names_are_refused_at_any_depth_and_in_any_case() {
        for path in [
            ".env", ".env.local", "a/.ENV", "prod.env", "certs/server.pem", "x.key", "x.P12", "id_rsa",
            "deploy/id_ed25519.pub", "credentials.json", "Credentials", ".aws/config", "a/.ssh/known_hosts",
            "secrets.json", "config/secrets.yaml", ".secrets", ".dev.vars", ".dev.vars.production",
            "auth.json", "teamclaude.json", "team.json", "terraform.tfstate.backup", "service-account-prod.json",
        ] {
            assert!(is_secret_path(path), "{path}");
        }
        for path in ["src/main.rs", "environment.ts", "docs/key.md", "keys.rs", "steam.json", "my_auth.json", "README.md"] {
            assert!(!is_secret_path(path), "{path}");
        }
    }
}
