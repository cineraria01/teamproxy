# 감사 보고 — teamproxy-unified-byok @ d08be37415df977a830123243e8b2608c1d48b6a (감사 ID atprndx-l90b3h, 1차)

읽기 전용 감사다. 원래 작업 트리는 바꾸지 않았고, 시험과 재현은 읽기 사본(`$HC_LANE_READ_COPY`)에서만 돌렸다. 재현할 때 띄운 프로세스는 없고, 남은 pid도 없음을 확인했다. 코어·서버는 직접 읽었다. CLI·GUI diff는 내부 서브에이전트(Opus)가 1차로 읽었고, 그 가운데 중간 지적은 줄 번호를 직접 다시 확인했다.

## 돌린 것
- 읽기 사본에서 `cargo test --workspace`를 돌려 **88 passed / 0 failed**가 나왔다. 수치는 cli 7, core 31, core_contracts 9, gui 14, platform 11, server 1, proxy_integration 13, xtask 2이고, 자체 점검의 88건과 같다.
- 통합 시험이 서버를 띄우는 19곳이 모두 `isolate_shared_byok` 또는 `shared_byok_config`로 임시 경로를 쓰는지 확인했다. 실제 `~/.config/teamproxy-byok.json`은 건드리지 않는다. 그 파일의 mtime(15:55)은 이 감사가 돌기 전 시각이다.
- 재현 1(풀별 재발급이 기본 ON을 끄는지): 임시 `TEAMPROXY_BYOK_CONFIG`와 `{"accounts":[]}` 풀 설정을 만들었다.
  - `teamproxy byok status --json`을 돌리면 `"enabled":true`가 나온다.
  - 이어서 `teamproxy byok rotate --json`을 돌린 뒤 status를 다시 보면 **`"enabled":false`**, `"apiKey":null`이 나온다.
  - 이때 풀 설정에는 `"byok": {"enabled": false, "apiKey": "byok-…"}`가 쓰여 있다.
- 재현 2(깨진 공용 파일): 공용 파일에 잘린 JSON을 넣고 `byok status --json`을 돌리면 `{"error":"error","message":"invalid JSON","ok":false}`가 나온다. 예전에는 풀 단위 상태가 항상 답했다.
- clippy와 3-OS check는 다시 돌리지 않았다. 레인이 `herdr-verify.sh`로 통과했다고 적었다.

## 자체 점검 대조
- 적힌 시험 이름은 모두 실제로 있고 통과한다. 호출자 점검(`is_allowed_byok_upstream_path`·`normalize_byok_config_with_shared` 호출자 갱신)도 사실이다.
- 빠진 이웃이 하나 있다. `rotate_byok_key`·`get_or_insert_with(Default::default)`로 byok 섹션을 **기본값(enabled=false)**으로 새로 만드는 자리를 보지 않았다. 이 자리들은 「byok 섹션 없음 = 기본 ON」이라는 새 의미와 충돌한다(지적 1).
- 「안티그래비티 활성 계정 고착」 수정이 원 지시문 범위 밖인데, 출처 표시가 없다(지적 3).

## 지적

### 1. 중간: 풀별 재발급과 로컬 무키 토글이 기본 ON 풀의 BYOK를 끈다
- **위치**
  - `crates/teamproxy-core/src/byok.rs:139` `rotate_byok_key`
  - 이를 부르는 곳: `crates/teamproxy-cli/src/commands.rs:2752`, `crates/teamproxy-gui/src/backend.rs:2171`, `crates/teamproxy-server/src/proxy.rs:1458·1463`
  - GUI 로컬 무키 토글: `crates/teamproxy-gui/src/backend.rs:2208`
- **무엇이 틀렸나**: 새 규칙에서 `byok` 섹션이 없는 풀은 공용 설정으로 **기본 ON**이다. 그런데 풀 재발급(CLI `byok rotate`, GUI 풀 카드 「재발급」, `POST /teamproxy/byok/rotate`)과 GUI 「로컬 무키 허용」 토글은 섹션이 없으면 `ByokConfig::default()`를 끼워 넣는다. 그 값은 `enabled: false`이고, `normalize_byok_config_with_shared`는 이를 「사용자가 명시적으로 끔」으로 읽는다. 키를 새로 받으려던 사용자의 풀이 조용히 꺼진다.
- **근거**: 위 재현 1. status가 `enabled:true`에서 `enabled:false`로 바뀌었다.
- **어긴 것**: 원 지시문 「기존 풀별 ON/OFF, 로컬 무키 허용, 재발급 기능도 자연스럽게 이어지게 유지」를 어긴다. 이 흐름을 덮는 시험도 없다.
- **고치는 방향**: 섹션이 없을 때 끼워 넣는 기본값이 「현재 실효 상태(공용 기준 ON)」를 따르게 한다. 예를 들어 rotate나 allow-local에서 새로 만들 때는 `enabled: true`로 둔다. 섹션 없음에서 재발급한 뒤에도 enabled가 유지되는지 확인하는 CLI·서버 시험을 더한다.

### 2. 중간: 공용 BYOK 파일 경로를 정하는 방식이 서버·CLI·GUI·install에서 다르다
- **위치**
  - 서버: `crates/teamproxy-server/src/proxy.rs:384` (`config.effective_shared_byok_path()`, 풀 설정의 `sharedByokConfig`를 따른다)
  - CLI: `crates/teamproxy-cli/src/commands.rs:2720·2772·2833·2869·2895·2920` (`get_shared_byok_path()`, 풀 설정 덮어쓰기를 무시한다)
  - GUI: `crates/teamproxy-gui/src/backend.rs:213·1986·2007·2016` (`get_shared_byok_path()`)
  - install: `crates/teamproxy-cli/src/commands.rs:3335-3340` (`cfg_dir.join(...)`, `--config-dir`을 따른다). 서비스 환경변수(`:3305` 부근)에는 `TEAMCLAUDE_CONFIG`·`TEAMCLAUDE_PROVIDER`만 넘긴다.
- **무엇이 틀렸나**
  - `install --config-dir X --service`로 설치하면 `X/teamproxy-byok.json`이 만들어진다. 하지만 서비스로 뜬 서버는 `default_config_dir()/teamproxy-byok.json`을 읽고, 없으면 거기에 **다른 마스터 키**를 만든다. 키가 둘로 갈라진다.
  - 풀 설정에 새 필드 `sharedByokConfig`가 있으면 CLI `auth set`·`rotate --shared`와 GUI 저장은 「성공」으로 끝난다. 그러나 서버가 읽는 파일과 다른 파일을 고친 것이다.
- **근거**: 위 줄들을 대조한 결과다. 시험은 늘 `TEAMPROXY_BYOK_CONFIG`를 주고 돌아서 이 차이가 드러나지 않는다.
- **고치는 방향**: 경로를 정하는 함수를 하나로 모은다. `--config-dir`을 받으면 서비스 환경변수에 `TEAMPROXY_BYOK_CONFIG`를 함께 넣고, CLI와 GUI도 풀 설정의 `effective_shared_byok_path()`를 쓴다. 쓰지 않을 덮어쓰기라면 `sharedByokConfig` 필드를 뺀다. 환경변수 없이 `--config-dir`만 주는 install 시험을 더한다.

### 3. 낮음: 원 지시문 밖의 AGY 활성 계정 수정에 출처와 「작업 중 발견해 함께 고침」 표시가 없다
- **위치**: `crates/teamproxy-core/src/account_manager.rs` (`apply_startup_priority`, `get_status`의 currentAccount, sticky 조건, `primary_model`)
- **무엇이 틀렸나**: 원 지시문 4대 축에 없는 수정이다. 커밋 메시지나 자체 점검에 지시 출처나 「작업 중 발견해 함께 고침」 표시가 없다.
- **확인한 것**: 시험 4건이 붙어 있고 통과한다. 고친 내용 자체에서 결함은 찾지 못했다.
- **덧붙임**: 변경 일부는 AGY만이 아니라 **모든 풀**에 적용된다.
  - `get_status`의 `currentAccount`는 이제 현재 계정을 쓸 수 없을 때 null 대신 「순서상 첫 가용 계정」을 보여 준다.
  - `apply_startup_priority`는 현재 계정을 쓸 수 없으면 우선순위와 상관없이 옮긴다.
- **고치는 방향**: 보고서에 출처와 표시를 적는다. 전 풀에 미치는 의미 변화도 보고에 적는다.

### 4. 낮음: 기존 BYOK 사용자에게는 「1계정 허용」이 적용되지 않는다
- **위치**: `crates/teamproxy-core/src/byok.rs:104-118` (`enable_byok`이 `min_usable_accounts`를 풀 설정에 명시적으로 저장한다)
- **무엇이 틀렸나**: 옛 판의 `byok on`은 `minUsableAccounts: 2`를 풀 설정에 적어 두었다. 그래서 이미 BYOK를 켠 사용자는 새 기본값 1을 받지 못하고, 계정이 1개면 계속 `429 headroom`을 받는다. 처음 깔릴 때 이미 있는 상태(운영 상태 ①)에 해당한다.
- **고치는 방향**: 의도라면 보고에 적는다. 아니면 옛 기본값 2와 정확히 같은 저장값을 1로 옮기는 일회성 보정을 넣는다. 그 보정이 사용자가 직접 정한 값과 구분되지 않는다는 점도 함께 적는다.

### 5. 낮음: 공용 파일이 깨졌을 때 세 곳의 동작이 서로 다르다
- **위치**
  - 서버: `crates/teamproxy-server/src/proxy.rs:384-390`, `:233-265` (파싱 실패하면 `None`이 되어 byok 섹션 없는 풀 전부가 **`error: null`인 채 조용히 꺼진다**)
  - CLI: `crates/teamproxy-cli/src/commands.rs:2921` (`ensure_shared_byok_config(..)?` 때문에 기존 풀 `byok status`까지 실패한다. 재현 2)
  - GUI: `crates/teamproxy-gui/src/backend.rs:213` (`.ok()` 뒤 기본값을 써서 「기본 ON」 배지를 보여 준다)
- **고치는 방향**: status는 공용 오류를 `sharedError` 같은 칸으로 알리고 풀 상태는 계속 답한다. 서버는 `error`에 원인을 넣는다.

### 6. 낮음: Basic Auth를 검증할 때마다 PBKDF2 10만 회를 async 실행기 위에서 동기로 계산한다
- **위치**: `crates/teamproxy-core/src/byok.rs:431-452`, 이를 부르는 `crates/teamproxy-server/src/proxy.rs:737`
- **무엇이 틀렸나**: Basic 헤더가 붙은 요청마다 캐시 없이 해시를 다시 계산한다. 그동안 tokio 워커가 막힌다. 루프백에서 Basic 헤더를 마구 보내면 CPU를 태울 수 있다.
- **고치는 방향**: `spawn_blocking`을 쓰거나, 성공한 자격증명을 (헤더의 SHA-256, 해시 판) 단위로 짧게 캐시한다.

### 7. 낮음: GUI 원격 클라이언트 모드에서 공용 카드가 로컬 파일만 보고 고친다
- **위치**: `crates/teamproxy-gui/src/backend.rs:1985-2020`, `:1526-1531`
- **무엇이 틀렸나**: 풀별 작업은 `resolve_pool_endpoint`를 거쳐 원격으로 간다. 반면 공용 카드는 로컬 `teamproxy-byok.json`만 다룬다. CLI는 원격 모드에서 `/teamproxy/byok/shared/*`를 부르니 GUI와 어긋난다.
- **고치는 방향**: 원격이면 제어 API를 쓴다. 아니면 카드를 「로컬 전용」으로 표시한다.

### 8. 낮음: `basicAuthEnabled` 표시가 공용 enabled를 무시한다
- **위치**: `crates/teamproxy-cli/src/commands.rs:2780`, `crates/teamproxy-gui/src/backend.rs:187`
- **무엇이 틀렸나**: 공용 BYOK가 꺼져 있어도 「Basic Auth 켜짐」으로 나온다. 실제 인증은 `enabled && has_basic_auth()`일 때만 Basic을 받는다.

### 9. 낮음: GUI 상태 전이에 자잘한 문제가 있다
- `crates/teamproxy-gui/src/state.rs:1017`: 다음 동작을 토스트 문장(`contains("재발급")`)으로 판단한다. 또 재발급이 성공해도 입력하던 비밀번호 칸이 지워진다.
- `crates/teamproxy-gui/src/views/byok.rs:361`: `on_submit`이 `busy` 상태를 보지 않아, 처리 중에 Enter를 누르면 저장이 겹쳐 돈다.
- `crates/teamproxy-gui/src/backend.rs:1985·2015`: rotate와 clear가 async 함수 안에서 잠금을 동기로 기다린다(최대 30초). set만 `spawn_blocking`을 쓴다.

### 10. 낮음: install·uninstall 주변에 남는 것이 있다
- **위치**: `crates/teamproxy-cli/src/commands.rs:3335-3360`
- **무엇이 틀렸나**
  - 이미 있던 파일의 약한 키를 고쳐 쓴 경우에도 `created:false`·「기존 설정 유지」로 표시한다.
  - `uninstall --purge`가 비밀 파일 `teamproxy-byok.json`을 남긴다.
  - 공용 파일 초기화가 실패하면 링크·서비스는 이미 만든 뒤라 반쯤 설치된 채 끝난다.

### 11. 낮음: 빠진 시험
- 공용 파일 `0600` 권한 확인
- 원격 클라이언트 모드에서 CLI `byok shared status/rotate`, `byok auth set/clear`
- `--password <pw>` 인자 형태와, 텍스트 출력에 비밀번호·해시가 없는지
- 깨진 공용 파일에서의 status
- GUI backend 공용 작업(rotate·set·clear)을 임시 경로로 돌리는 시험

## 운영 상태 점검(①~④)
- **① 처음 깔릴 때 이미 있는 상태**
  - 지적: 옛 풀 설정의 `minUsableAccounts: 2`(지적 4).
  - 지적: `byok` 섹션이 없는 풀은 깔리자마자 ON이 되지만, 재발급이나 무키 토글을 한 번 누르면 꺼진다(지적 1).
  - 확인함: 공용 파일이 없으면 서버·GUI·CLI 중 처음 뜬 쪽이 잠금 아래에서 만든다. 6개 풀이 동시에 떠도 잠금 안에서 다시 읽으므로 키는 하나다(`ensure_shared_byok_config`의 잠금 후 재확인, 시험 `ensure_shared_byok_config_initializes_preserves_and_repairs_safely`).
- **② 두 번째 실행**
  - 확인함: 유효한 파일은 다시 쓰지 않는다(mtime 불변 시험). install을 다시 돌려도 `created:false`로 키를 보존한다(cli 시험).
- **③ 순서가 반대일 때**
  - 확인함: 서버가 돌고 있을 때 CLI·GUI가 파일에 바로 써도, 서버가 요청마다 파일 바이트를 비교해 재시작 없이 반영한다(`shared_byok_control_api_and_cross_pool_zero_restart_hot_reload`).
  - 지적: 파일 경로가 다르면 반영되지 않는다(지적 2).
- **④ 외부 서비스 가정**
  - Codex 업스트림 `https://chatgpt.com/backend-api/codex/models`·`/responses`: Codex CLI가 실제로 같은 base에서 `/responses`·`/models`를 부른다. teamcodex는 `TEAMCODEX_BASE_URL=http://127.0.0.1:<port>/codex`이고, 그 경로는 정규화 뒤에도 `/responses`라 무회귀다.
  - AGY `/v1internal:*`: 기존 비BYOK 경로와 같은 RPC다.
  - Cursor `/v1/models`·`/v1/chat/completions`: 로컬 `handle_cursor_openai_http`가 처리한다.
  - 시험 대역 말고 실제 업스트림을 호출해 보지는 않았다(시험 규칙상 외부 호출 금지).

## 확인했고 결함이 없던 것
- **암호 구현**: PBKDF2와 HMAC이 RFC 4231·6070 벡터와 맞는다. 비교는 상수 시간이다. 해시 형식이 잘못되면 거부하고, 반복 횟수는 1부터 2,000,000까지로 묶여 있다.
- **비밀번호 노출**: 서버 응답·CLI 출력·GUI 상태에 비밀번호 원문이나 `passwordHash`가 없다. 새 로그 줄에도 비밀이 없다. 마스터 키는 지시대로 로컬 루프백·Tailscale 제어면에서만 보인다. `/teamproxy/*` POST는 기존대로 루프백 Host 검사와 cross-site 거부를 거친다.
- **Codex 경로 정규화**: `/codex`·`/v1`을 세그먼트 경계에서만 벗긴다. `/v10`, `/v1beta`, `/codex2`는 건드리지 않는다(단위 시험).
- **허용 목록**: Agy `/v1internal:` 허용 목록은 영숫자와 `:-_`만 받고, `/` 하위 경로와 `..`은 막는다. 다른 풀에서는 막는다. Cursor는 `/teamcursor-lane`, `/v1/teamcursor-lane`, `/openai/v1`, OAuth, 제어 경로를 계속 막는다.
- **명시적 끔 존중**: 풀의 명시 `enabled:false`와 공용 `enabled:false`가 지켜진다. 원격에서 꺼져 있으면 `409 byok_off`이고, 그때 prefix는 풀 값, 공용 값, 기본값 순으로 정해진다.
- **규칙 준수**: 순수 Rust만 쓰고 새 크레이트를 더하지 않았다. OS `#[cfg]`는 플랫폼 크레이트 밖에 새로 생기지 않았다.

```hc-findings
중간	crates/teamproxy-core/src/byok.rs:139	풀별 재발급·로컬 무키 토글이 byok 섹션 없는 기본 ON 풀을 enabled:false로 만들어 BYOK가 꺼짐
중간	crates/teamproxy-cli/src/commands.rs:3335	공용 BYOK 파일 경로 결정이 서버(sharedByokConfig)·CLI·GUI·install(--config-dir)에서 달라 키가 갈라지거나 반영 안 됨
낮음	crates/teamproxy-core/src/account_manager.rs:514	지시문 밖 AGY 활성 계정 수정에 출처·「작업 중 발견해 함께 고침」 표시 없음, 전 풀 currentAccount 의미 변화
낮음	crates/teamproxy-core/src/byok.rs:117	옛 byok on이 저장한 minUsableAccounts 2가 남아 기존 BYOK 사용자는 1계정 허용 미적용
낮음	crates/teamproxy-cli/src/commands.rs:2921	깨진 공용 파일에서 CLI status 실패·서버 조용히 전 풀 off(error null)·GUI 기본값 표시로 동작 불일치
낮음	crates/teamproxy-core/src/byok.rs:451	Basic Auth 검증마다 PBKDF2 10만 회를 async 실행기에서 캐시 없이 동기 계산
낮음	crates/teamproxy-gui/src/backend.rs:1985	GUI 원격 클라이언트 모드에서 공용 카드가 로컬 파일만 읽고 고침
낮음	crates/teamproxy-cli/src/commands.rs:2780	basicAuthEnabled 표시가 공용 enabled를 무시
낮음	crates/teamproxy-gui/src/state.rs:1017	GUI 공용 카드 상태 전이를 토스트 문장으로 판단·Enter가 busy 무시·rotate/clear 동기 잠금
낮음	crates/teamproxy-cli/src/commands.rs:3341	install 수리 시 created false 표시·uninstall --purge가 공용 비밀 파일 남김·반쯤 설치
낮음	-	0600 권한·원격 CLI shared 경로·--password 인자·깨진 파일·GUI 공용 작업 시험 누락
```

판정: 높음 0·중간 2·낮음 9
