# 감사 tp-chatgpt-tasks-1227 — 3dd4272c1022a9dfd0004fcefc9af36ed3d5afcf (1차)

모델 claude-opus-5-6. 판정: **높음 0 · 중간 3 · 낮음 7**. 코드는 고치지 않았다. 재현은 `$TMPDIR` 안의 따로 뜬 사본에서만 했다.

관문(스위치 · 계정 · 폴더 · 기록), 적용 전 확인, 링크 · 하드링크 차단, 한 번만 실행, 업그레이드 보류는 지시문대로 돈다. 고칠 것은 사본 정리가 실패할 때의 상태 하나와, 사본 밖을 읽을 수 있는 빈틈 둘이다.

아래 `tasks/…`는 모두 `crates/teamproxy-core/src/chatgpt_tools/tasks/…`다.

## 중간

### 1. 읽기 전용 폴더가 남으면 사본이 영영 안 지워지고, 중단된 작업은 계속 「하는 중」이다
- 자리: `tasks/store.rs:270`(`remove_dir`), `tasks/mod.rs:148`(`settle_orphans`)
- 무엇: 지우기가 `fs::remove_dir_all` 하나라, 작업이 만든 `0555` 폴더가 있으면 권한 오류로 끝난다. `settle_orphans`는 `remove_work → remove_changes → finish`를 `and_then`으로 이어, 지우기가 실패하면 `interrupted`를 적는 `finish`까지 가지 않는다.
- 재현(가짜 codex, 일반 사용자):
  - 작업이 `$TMPDIR/ro`를 `chmod 555`로 남김 → `status=completed`인데 `work/`가 남음. `recover()` 뒤에도 남음.
  - `running` 기록 + 읽기 전용 폴더(서버가 갑자기 죽은 모양을 손으로 만듦) → `recover()` 뒤 `Running`, `request_cancel` 뒤 `Ok(Running)`, ChatGPT의 `task_status`도 `running`. CLI는 「서버가 1초쯤 안에 멈춥니다」라고 하지만 멈출 작업이 없다.
- 어긋난 조건: 돌리는 법 4 「사본을 지운다(빌드 결과물이 수 GB다)」, 6 「다시 뜨면 `interrupted`로 적는다」. 로그 경고 말고는 사용자가 알 길이 없고, `prune`도 같은 함수라 못 지운다.
- 방향: 지우기 전에 (링크를 따라가지 않고) 폴더의 소유자 쓰기 권한을 되살린다. 상태 기록은 지우기 성패와 떼어 먼저 적는다. 시험 둘(정상 끝 · 죽은 서버).
- 덧붙임(코드로만 봄): `run.rs:142`의 `.git` 복사는 멈춤 때 기다리지 않고 버려져, 지우는 동안 계속 쓸 수 있다. 다음 시작 때 지워지니 따로 세지 않았다.

### 2. 옛 이름의 cargo 로그인 파일 `~/.cargo/credentials`를 작업이 읽을 수 있다
- 자리: `tasks/profile.rs:91`
- 무엇: `~/.cargo` 전체가 읽기인데 막는 것은 `credentials.toml`뿐이다. cargo는 확장자 없는 옛 `credentials`도 읽는다. 작업이 그 내용을 요약이나 바뀐 내용에 적으면 ChatGPT로 나간다.
- 근거: 만들어지는 설정에 deny가 `credentials.toml` 한 줄뿐이다. crates.io 토큰 꼴(`cio…`)을 넣은 글은 `redact_tokens`를 그대로 지나온다(돌려 봄). `CLAUDE.md`의 「programs only, never a folder with settings or logins」와도 다르다. 진짜 codex로 읽어 보지는 못했다. 이 기계에는 그 파일이 없다.
- 방향: `"~/.cargo/credentials" = "deny"`를 더한다. `~/.cargo/config.toml`(레지스트리 토큰 · 프록시 비밀번호가 들 수 있음)과 `~/.nvm/versions/**/etc/npmrc`도 함께 따진다.

### 3. 격리 검사는 통과하는데 실제 실행은 격리되지 않는 설정이 있을 수 있다
- 자리: `tasks/profile.rs:149`(`sandbox_args`), `tasks/run.rs:252`
- 무엇: 검사는 `codex sandbox -P task`로 프로필을 **직접 지정**하고, 실행(`codex exec`)은 `default_permissions`에 **맡긴다**. 공식 문서(https://learn.chatgpt.com/docs/permissions)는 읽힌 설정 파일 **어디든** `sandbox_mode`가 있으면 `default_permissions` 대신 옛 설정을 쓴다고 한다. 전용 `CODEX_HOME`은 사용자 설정만 빼고, 시스템 설정 `/etc/codex/config.toml`은 빼지 못한다.
- 결과: 그 파일에 `sandbox_mode`가 있으면 검사는 통과하고 작업은 사본 밖을 읽을 수 있다. 검사가 막아야 할 바로 그 경우다. 코드 · 시험 · 보고 어디에도 이 가정이 없다.
- 확인 정도: 문서와 코드로 추론한 것이다. 이 기계에 codex가 없어 **재현하지 못했다**. 이 기계에는 `/etc/codex`가 없고 맥은 못 봤다.
- 방향: 검사도 `-P` 없이 돌려 실행과 같은 길로 프로필을 고르게 한다(지휘 실측에서 `-P` 없이도 같은 결과였다). 시스템 · 관리 설정에 `sandbox_mode`가 있으면 거절한다. 맥에서 그 파일을 둔 채 한 번 확인한다.

## 낮음
1. `tasks/apply.rs:292` — 적용이 도중에 끊긴 뒤 사용자가 그 파일을 고치면 빠져나갈 길이 없다. 재현: `apply`는 `Conflicts(Changed)`, `discard`는 `NotReady(Applying)`. `prune`도 `Applying`은 안 지워 「적용을 기다림 1개」가 계속 남는다. 방향: 끊긴 적용도 버릴 수 있게 하고 이미 쓴 파일을 알린다.
2. `tasks/apply.rs:195` — 되돌리기가 지운 파일의 권한을 잃는다. 재현: `0600` 파일이 `RolledBack` 뒤 `0664`. 「모두 되돌렸습니다」와 다르다. 방향: 원래 mode를 함께 간직한다.
3. `tasks/apply.rs:140` — 맡긴 뒤 사용자가 붙인 실행 권한이 적용 때 말없이 사라진다. 재현: 내용만 바꾼 작업 + 그사이 `chmod 755` → 적용 성공, 실행 권한 없음. 방향: `executable_changed`일 때만 바꾸거나 충돌로 본다.
4. `tasks/copy.rs:313` — 폴더를 같은 이름의 파일로 바꾼 결과는 적용할 수 없다. 재현: `rm -r src; echo x > src` → 안의 파일은 「지움」이 아니라 뺀 것으로 세고, 적용은 「심볼릭 링크이거나 일반 파일이 아닙니다」로 거절. 아무것도 쓰지 않으니 안전하지만 까닭이 틀리다.
5. `tasks/run.rs:212` — `child.wait()`로 거둔 뒤의 pid를 `kill_task_processes`에 그대로 준다. 그 함수의 약속(「아직 그 프로세스인지 확인하고 아니면 `None`」)과 다르다. pid가 바로 다시 쓰이면 남의 프로세스를 멈출 수 있으나 틈이 아주 짧다(코드로만 봄).
6. `tasks/mod.rs:282` — Windows는 디스크 여유가 늘 `None`이라 `sandbox_unavailable`이 아니라 `disk_low`로 거절된다. 지시문 3번 · README의 「먼저 하는 검사에서 거절」과 다르고, 사용자는 디스크 문제로 안다(코드로만 봄).
7. `tasks/run.rs:251` — 맥에서 하드링크 검사 결과가 아직 없다(`.qa/carry/hardlink.md` 없음). 맥이 `ln`을 허용하면 검사가 늘 거절해 맡기기가 맥에서 시작하지 않는다. 막는 쪽이라 새지는 않는다. 켜기 전에 꼭 본다. 레인 보고에도 적혀 있다.

## 운영 상태 네 가지
- ① 쌓인 상태에 처음: 확인함(코드) — 맡기기 스위치는 `#[serde(default)]`라 옛 설정에서 꺼짐. 작업 기록이 없으면 `recover`는 바로 끝난다.
- ② 두 번째: 지적(중간 1) — 앞 작업의 읽기 전용 폴더가 남으면 다음 정리도 실패한다. 같은 요청 두 번 · 두 번 적용은 시험으로 확인함.
- ③ 순서 반대: 확인함(코드 · 업그레이드 시험) — 시작은 자기를 센 뒤 `draining`을 보고, 넘어가기는 `draining`을 켠 뒤 센다. 서버 종료는 요청 10초 + 작업 20초로 45초 유예 안이다.
- ④ 바깥 가정: 지적(중간 3, 낮음 7).

## 돌려 본 것
- 통과: core `chatgpt_tasks` 11 · core `chatgpt_tools` 36 · platform `unix_` 23, `beneath` 1 · server 통합 4, `upgrade_watcher`/`chatgpt_tools` 27 · CLI `chatgpt` 15, `chatgpt_tasks` 1. 실패 0.
- 시험이 규칙을 지키는지: 새 기능이라 origin/main에는 시험이 부를 API가 없다. 대신 사본에서 규칙 넷을 뺐다. `.codex` 제외 · 자가 검사의 하드링크 확인 · 결과의 하드링크 빼기를 빼니 시험 셋이 실패했다. 1초 살핌의 맡기기 스위치 확인을 빼니 `work_stops_as_soon_as_it_is_no_longer_allowed`가 끝나지 않아 60초 제한에 끊겼다(통과하지 못함).
- 그때 끊긴 시험이 가짜 codex 프로세스 셋을 남겼다. 시험용 파이프를 닫아 스스로 끝나게 했다.
- 자체 점검 파일: 적힌 시험 이름이 실제로 있고 돌았다. 위 중간 셋은 거기에 없다.

## 못 봄 (까닭)
- 진짜 codex의 격리 · 맥에서 도는 시험: 이 기계에 codex가 없고 맥이 아니다.
- 저장소 전체 검증은 감사에서 금지라 돌리지 않았다. clippy와 다른 OS check도 따로 돌리지 않았다. 레인은 통과했다고 적었다.

```hc-findings
중간	crates/teamproxy-core/src/chatgpt_tools/tasks/store.rs:270	읽기 전용 폴더가 남으면 사본이 안 지워지고 중단된 작업이 계속 running으로 남음
중간	crates/teamproxy-core/src/chatgpt_tools/tasks/profile.rs:91	옛 cargo 로그인 파일 ~/.cargo/credentials를 작업이 읽을 수 있음
중간	crates/teamproxy-core/src/chatgpt_tools/tasks/profile.rs:149	격리 검사는 -P로 직접 지정하고 실행은 default_permissions라 시스템 설정의 sandbox_mode를 못 잡음
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/apply.rs:292	도중에 끊긴 적용은 파일이 바뀌면 적용도 버리기도 안 됨
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/apply.rs:195	되돌리기가 지운 파일의 권한을 잃음(0600이 0664로)
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/apply.rs:140	맡긴 뒤 사용자가 붙인 실행 권한이 적용 때 말없이 사라짐
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/copy.rs:313	폴더를 같은 이름의 파일로 바꾼 결과는 틀린 까닭으로 적용이 거절됨
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/run.rs:212	거둔 뒤의 pid를 확인 없이 프로세스 정리에 넘김
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/mod.rs:282	Windows가 격리 불가가 아니라 디스크 부족으로 거절됨
낮음	crates/teamproxy-core/src/chatgpt_tools/tasks/run.rs:251	맥의 하드링크 검사 결과가 없어 맥에서 맡기기가 시작하는지 모름
```
