# 감사 atpssco-9u7awp — teamproxy-hardening-core-server @ 7c7bb52193c1879f7bf7c8858d286863e2211ecc

- 범위: `git diff origin/main...7c7bb52` (24파일, +6559/−627), 원 지시문 `teamproxy-hardening-core-server-run.md` 1~20번, 자체 점검 `teamproxy-hardening-core-server.precheck.md`
- 방법: 읽기 전용 사본(`$HC_LANE_READ_COPY`, 같은 커밋)에서 영역 넷으로 나눠 병렬 감사했다. ① remote·proxy 보안 ② core byok·config·sse·providers ③ account_manager·warmup ④ cursor_h2·cursor_lane·lifecycle·app_json·시험. 감사자 지적 가운데 높음·중간은 감사 리드가 코드를 다시 읽고 재현을 직접 돌려 확인했다. 작업 트리·브랜치는 건드리지 않았다.
- 실행 모델: Opus 5.5(리드·감사자 모두).

## 판정: 착지 불가 — 높음 1 · 중간 4 · 낮음 27

### 높음

**H1. 원격 릴레이의 제어면 차단을 `%2f` + `..` 경로로 뚫을 수 있다 (지시문 1번 「치명-1」 미충족)**
- 자리: `crates/teamproxy-server/src/remote.rs:882` `relay_target_allowed`, `:849` `normalized_path_segments`, `:1013` `format!("{target_base}{effective_path}")`
- 무엇이 틀렸나:
  - 검사는 `%2f`를 `/`로 디코딩한 뒤 `..`를 적용한다.
  - 실제로 보내는 URL은 reqwest/url 크레이트가 만든다. url 크레이트는 `%2f`를 풀지 않은 채 `..`만 계산한다.
  - 그래서 검사는 경로를 `/reload`나 `/v1` 같은 비-제어 경로로 보고 통과시킨다. 원격에는 원격 토큰(`x-api-key`)을 단 `/teamproxy/reload`·`/teamproxy/accounts/<n>/use`·`/teamproxy/byok/status`·`/teamclaude/reload`가 나간다.
- 근거: 감사 리드가 임시 크레이트(사본의 `start_remote_relay_on_port`를 그대로 부름)로 직접 재현했다.
  ```
  POST /teamproxy/reload                                       -> 403 (upstream 미접촉)
  POST /teamproxy/a%2f..%2f..%2f..%2fv1/../reload              -> 200, upstream: POST /teamproxy/reload
  POST /teamproxy/accounts/1/a%2f..%2f..%2f..%2f..%2fv1/../use -> 200, upstream: POST /teamproxy/accounts/1/use
  GET  /teamproxy/byok/x%2f..%2f..%2f..%2fv1/../status         -> 200, upstream: GET /teamproxy/byok/status
  POST /teamclaude/x%2f..%2f..%2fv1/../reload                  -> 200, upstream: POST /teamclaude/reload
  url crate: https://h/teamproxy/a%2f..%2f..%2f..%2fv1/../reload -> https://h/teamproxy/reload
  ```
  `relay_target_allows_only_exact_read_only_status_paths_on_the_control_surface`의 우회 28가지에는 이 꼴이 없다.
- 영향:
  - 브라우저는 Host·교차 출처 검사가 여전히 막는다.
  - 같은 기계의 비-브라우저 로컬 호출자(다른 OS 사용자, 샌드박스 프로세스 등 설정 파일을 못 읽는 쪽)는 원격 풀의 계정 전환·끄기, `reload`, BYOK 상태 조회·변경을 원격 토큰 권한으로 할 수 있다.
  - 이 기계의 `teamclaude.json`이 바로 client(릴레이) 모드라 실제로 쓰이는 경로다.
- 고치는 방향:
  - 검사와 송신이 같은 URL을 보게 한다. `Url::parse(format!("{target_base}{path}"))`로 실제 송신 URL을 먼저 만들고, 그 `url.path()`와 디코딩 정규화 결과 중 하나라도 제어 경로면 403을 낸 뒤, 검사한 그 URL을 그대로 보낸다.
  - 또는 `canonical_byok_pathname`처럼 `%2f`·`%5c`·`%2e`·`\`·`.`/`..` 세그먼트가 있으면 바로 거부하는 규칙을 재사용한다.
  - 위 4가지 꼴을 회귀 시험으로 넣는다.

### 중간

**M1. 원격(Tailscale Serve) `POST /teamproxy/byok/enable`·`/rotate`가 풀 BYOK 키를 평문으로 돌려준다 (지시문 2번의 status null 처리가 무력해짐)**
- 자리: `crates/teamproxy-server/src/proxy.rs:2329-2370`(응답 `"apiKey": enabled_res.api_key`, :2363), `:2401` rotate 응답
- 무엇이 틀렸나: `enable_byok`은 이미 켜진 풀이면 기존 키를 그대로 돌려준다. 그래서 원격 호출자가 빈 본문이나 `{}`로 부르면 아무것도 바꾸지 않고 평문 키만 받는다. status는 `apiKey: null`로 막았지만 enable이 같은 정보를 그대로 내준다. rotate도 새 키를 원격에 평문으로 돌려준다.
- 근거: 직접 재현했다(키는 가림).
  ```
  REMOTE GET  /teamproxy/byok/status          -> 200 {"apiKey":null,"hasKey":true,...}
  REMOTE POST /teamproxy/byok/enable body={}  -> 200 {"apiKey":"byok-0a80…a447","generated":false,...}
  REMOTE POST /teamproxy/byok/enable body=""  -> 200 {"apiKey":"byok-0a80…a447",...}
  ```
  `remote_serve_cannot_read_or_change_shared_byok_or_read_plaintext_keys`는 원격 enable을 `allowLocalWithoutKey`가 든 본문으로만 본다.
- 고치는 방향:
  - `is_remote_serve`일 때 enable·rotate 응답의 `apiKey`를 `null`로 내고 `hasKey`만 둔다. status와 같은 규칙 함수 하나로 처리한다.
  - 원격 rotate 자체를 허용할지는 지휘가 정한다.
  - 시험을 추가한다.

**M2. 릴레이 응답 헤더 제한 300초가 Codex 연속 대기 기본값 15분과 충돌해, 원격 클라이언트가 5분에 504를 받는다**
- 자리: `crates/teamproxy-server/src/remote.rs:55`(`response_headers: Duration::from_secs(300)`), `:1041`. 충돌하는 값은 `crates/teamproxy-core/src/config.rs:23` `DEFAULT_CONTINUITY_MAX_WAIT_MS = 15분`, `proxy.rs:2766`.
- 무엇이 틀렸나: 원격 서버는 풀이 소진되면 응답 헤더를 보내기 전에 연속 대기로 최대 15분을 기다린다. 예전 릴레이는 기한이 없어 그 대기를 그대로 전했다. 이제 릴레이 모드의 원격 클라이언트는 5분에 504로 끊긴다. 원격 `upstreamResponseTimeoutMs`를 300초보다 키운 설정도 같다.
- 근거: 300초는 지시문 16번 값을 그대로 따랐다. 지시문 값과 기존 운영 기본값(연속 대기 15분)이 서로 어긋나는데, 이 경우를 덮는 시험이 없다. 깔리는 순간 운영 상태(①)에서, 이 기계처럼 client 모드인 풀은 곧바로 이 경로를 탄다.
- 고치는 방향(지휘 판단):
  - 헤더 제한을 원격 연속 대기 상한 + 응답 제한 이상으로 잡거나 설정에서 읽는다.
  - 또는 헤더 대기 대신 연결 생존만 본다.

**M3. Codex `single_active`: 재시도 요청 하나(exclude에 현재 계정)가 풀 전체를 다른 계정으로 옮긴다**
- 자리: `crates/teamproxy-core/src/account_manager.rs:4370-4403` `single_active_target`(마지막 분기 `:4400`에서 `current_index = best`)
- 무엇이 틀렸나:
  - 5xx·네트워크 오류·401 재시도처럼 요청 하나에만 쓰는 exclude에 현재 계정 a가 있으면, a가 멀쩡해도 `current_index`가 b로 바뀌고 그대로 남는다.
  - a가 처리 중이면 그 재시도와 이후 일반 요청이 모두 a가 빌 때까지 대기열에 묶이고, 그 뒤 풀은 b로 영구히 옮겨 간다.
  - 함수 주석(「현재 계정은 수동 지정·재평가·사용 불가일 때만 바뀐다」)과 어긋나고, 비-single 경로(exclude가 있으면 `current_index`를 건드리지 않음)와도 다르다.
- 근거: 감사자가 임시 사본에서 시험으로 재현했다. a 처리 중 `exclude={a}` → None, `current_index` = b. 이어서 exclude 없는 일반 요청도 None이었다. 옛 코드는 재시도만 None이고 풀은 a에 남았다. 리드가 코드 경로를 다시 읽어 확인했다(`cur_id.filter(!excluded)`가 None이 되어 마지막 분기로 떨어진다). 시험이 없다(운영 장면 ③ 순서 반대).
- 고치는 방향: 현재 계정이 이 요청의 exclude 때문에만 빠진 경우는 모델 우회처럼 처리한다. `select_best(exclude)`만 돌려주고 `current_index`는 그대로 둔다. 회귀 시험을 넣는다.

**M4. Codex `single_active`: 다른 모델 우회 요청 하나가 처리되는 동안 풀 전체가 멈춘다(반대 방향도 같다)**
- 자리: `crates/teamproxy-core/src/account_manager.rs:4470`(`serving_busy_id() != chosen_id` → None), `single_active_target`의 `keep_current_sticky` 우회 분기
- 무엇이 틀렸나:
  - 현재 계정 a가 지원하지 않는 모델의 요청은 b로 우회한다. 이때 `serving_account_id`가 b가 된다.
  - 기본 모델 요청은 목표가 a라서 b가 빌 때까지 None/대기다. Codex 스트림은 몇 분씩 간다.
  - 반대로 a가 바쁠 때 우회 요청은 a가 빌 때까지 기다린다.
  - 프록시는 이 None을 「소진」으로 받는다. 그래서 `fallback_queue`가 있으면 모델 강등이 대기보다 먼저 돌 수 있고(추정), 연속 대기를 넘기면 429가 된다.
- 근거: 감사자가 임시 사본 시험으로 재현했다(b에서 우회 요청 진행 중이면 일반 요청이 None). 옛 코드는 바쁜 계정에서 그대로 처리했다(대신 `current_index`가 옮겨 가는 다른 버그가 있었다). `codex_model_bypass_keeps_the_current_pick`은 우회 요청을 반납한 뒤에 일반 요청을 보내 이 경우를 못 본다.
- 고치는 방향:
  - 바쁜 계정이 우회 처리 중일 뿐이면 `current_index`는 그대로 두고 처리 가능한 요청을 합류시킨다.
  - 수동·재평가·사용 불가 전환에서만 drain을 기다리게 한다.
  - proxy가 「전환 대기」와 「소진」을 구분하는 방안을 검토한다.
  - 진행 중 우회 + 일반 요청 시험을 넣는다.

### 낮음 (나중에 고쳐도 됨)

**remote·proxy**
1. `proxy.rs:2575` `bearer_credential`(공백만 구분)과 `remote.rs` `presented_keys`(공백·탭)가 다르다. Host 판정도 `admit_local_teamproxy`(:1717)·`loopback_request_fence`(:1777)·릴레이(:978)의 세 벌이 Host 없음·반복을 서로 다르게 다룬다. 규칙별 함수 하나로 합친다(원칙 4).
2. (추정) 루프백 Host 펜스(`proxy.rs:1337-1343`, `:1476-1481`)가 맞는 프록시 키를 낸 요청도 막는다. macOS Docker Desktop의 `host.docker.internal`처럼 루프백 상대로 보이는 연결이 깨질 수 있다(자체 점검도 남은 위험으로 적음). 키가 맞으면 펜스를 건너뛰어도 재바인딩 방어는 유지된다.
3. 엄격해진 Host 판정 때문에 `Host 0.0.0.0:port`·`localhost.`·`127.0.0.2`·`[::ffff:127.0.0.1]`이 403이다(직접 재현). `ANTHROPIC_BASE_URL=http://0.0.0.0:3456` 같은 기존 설정이 깨지므로 착지 안내에 적는다.
4. 원격에서 GUI `byok_set_allow_local`(`teamproxy-gui/src/backend.rs:2897-2945`), CLI `byok shared status|rotate|auth`·`byok enable --allow-local` 갈래가 이제 403이다. 화면·CLI에 「원격에서는 할 수 없음」 안내가 필요하다(후속 레인 `teamproxy-polish-cli-platform-gui` 몫).

**core byok·config·providers**
5. `byok.rs:621-653`: PBKDF2 슬롯이 차면 바로 429를 낸다. 성공한 인증을 기억하지 않아, 정상 Basic Auth 클라이언트도 동시 5개 이상이면 일부가 429를 받는다. 틀린 비밀번호를 계속 보내면 Basic 사용자 전체가 429가 된다(API 키 사용자는 영향 없음). 성공 다이제스트를 짧게 기억하거나 짧게 기다린다.
6. `byok.rs:1112-1117`: Agy RPC 허용 목록은 대소문자를 무시하고 `providers/agy.rs:681` `is_agy_inference_path`는 정확히 비교한다. 같은 판정이 두 벌이다.
7. (추정) `byok.rs:1118-1119`: Agy 풀 BYOK의 `/v1/*`가 통째로 열려 있다. 업스트림 `/v1` 아래에 계정 변경 메서드가 있다면 RPC 허용 목록을 돌아갈 수 있다(업스트림 목록 미확인).
8. `config.rs:657-671` `is_loopback_bind_host`와 `proxy.rs:943-952` 바인드 해석이 따로 있다(`LOCALHOST`·앞 공백·`[::]` 처리 차이). 서버가 어차피 뜨지 않아 구멍은 아니다. 공용 해석 함수 하나로 합친다.
9. `config.rs:1328-1332`: `authorization|cookie` 규칙이 줄 끝까지 가려 진단 문구도 사라진다. 따옴표 값은 닫는 따옴표까지만 가린다.
10. `providers/gateway.rs:247-251`: `%2f`를 무조건 거부해, 슬래시를 인코딩한 모델 ID 조회(`models.retrieve("openai/gpt-4o")`)가 400이 된다. 지시문이 명시한 동작이라 운영 참고용이다.
11. `providers/mod.rs:242-253`: 이전 로그인 탭의 state 불일치 콜백에 400만 보내고 계속 기다린다(최대 600초). 보안 의도는 맞다. 400 본문에 「새 로그인 링크를 쓰세요」 한국어 안내를 넣는다.
12. (추정) `providers/cursor.rs:586-597`: 새 deny 항목(`Bash(**)`·`Grep(**)`·`MCP(**)` 등)의 철자가 cursor-agent 형식인지 확인하지 못했다. 이 기계에 cursor-agent가 없다. 실제 방어선은 hooks.json preToolUse라 보안 문제는 아니지만, cursor-agent가 모르는 항목을 거부하면 레인 실행이 깨질 수 있다. cursor-agent가 있는 기계에서 한 번 실행해 확인한다.

**account_manager·warmup**
13. `account_manager.rs:4379`: 재평가가 `select_best(None, …)`로 exclude를 무시한다. 제외된 계정으로 옮겨 가 그 요청이 None이 될 수 있다.
14. `account_manager.rs:2474-2489` `ensure_token_fresh_if_matching`: 첫 리프레시가 실패하면 대기자마다 같은 리프레시 토큰으로 다시 네트워크 요청을 보낸다(토큰 서버 500, 동시 401 6건 → 6회. 감사자 재현). 옛 코드와 같아 회귀는 아니다.
15. `proxy.rs:567` `TokenPersister::save_once`: 지시문 16번의 선제 `still_holds_tokens` 검사 때문에, 저장 전에 두 번 회전(at-1→2→3)하면 디스크에 at-1이 남아 CAS가 실패한다. 이어서 `disk_is_staler`가 거짓이면 회전돼 못 쓰는 at-1/rt-1을 다시 채택할 수 있다. 조건이 드물지만 데이터 손실 종류다. 선제 검사 대신 재시도 때만 확인하는 방식을 검토한다.
16. `warmup.rs:1497`: 종료가 시작 직후 측정 태스크 전체를 시간 제한 없이 기다린다. 상류가 느리면 launchd 종료 제한과 겹칠 수 있다(추정).
17. `account_manager.rs:2430` `refresh_lock`·`reset_credit_flight`: 계정 제거 뒤 늦게 온 호출이 항목을 다시 만든다(작은 누수).
18. `account_manager.rs:3099` `import_quota_snapshot`: 이름 매칭이 순서에 좌우된다. uuid 없는 계정이 uuid가 정확히 맞는 계정보다 앞에 있으면 먼저 잡힌다. uuid 정확 일치 → 이름 두 단계로 바꾼다.

**cursor·lifecycle·app_json·시험**
19. `server/lifecycle.rs:631-646` `wait_ready`(Service·Legacy 경로): 재시작 전후 서버 신원(pid·start token)을 구분하지 않는다.
    - Windows `schtasks /End`→`/Run` 사이에 옛 서버가 남아 있거나, 따로 띄운 데몬이 포트를 쥔 채 서비스가 설치돼 있으면 「재시작됨」으로 잘못 보고한다(`core/lifecycle.rs:196` `plan_restart`는 서버 pid가 서비스 pid인지 보지 않는다).
    - 감사자는 중간으로 냈다. 리드는 낮음으로 조정했다. 지금 호출처가 0이고, 기존 CLI(`commands.rs:999`)는 서비스 재시작 뒤 아예 기다리지 않으므로 착지 순간의 회귀가 아니다.
    - **후속 레인이 이 함수를 단일 경로로 쓰기 전에 반드시 고친다.**
20. `server/lifecycle.rs:739-763`: SIGHUP을 보내기 직전에 신원을 다시 검증하지 않는다(처음 probe 뒤 HTTP sync 최대 3초). pid 재사용 창이 작다.
21. `server/lifecycle.rs:305-313`, `:336-341`: probe가 `.server.json` 포트와 넘겨받은 port가 같은지 보지 않는다. 다른 포트에 뜬 검증된 서버가 있으면, 설정 포트를 쥔 검증 안 된 프로그램에 `http_sync`가 프록시 키를 보낼 수 있다. 주석의 약속과 어긋난다.
22. `core/app_json.rs:194-201` `offline_subscription_error_reason`: 풀 조건이 없다(`subscription-disabled`는 Anthropic, `-ended`는 Codex 전용). GUI 판(`gui/backend.rs:1455`)으로 교체할 때 빠지므로 pool 인자를 받게 한다.
23. `core/lifecycle.rs:28-43` `multicall_command_needle`: pool과 무관하게 `"team"`이다. start token이 없는 옛 기록에서는 `steam`·`teamviewerd` 같은 남의 프로세스도 통과한다(기존 CLI·GUI와 같아 회귀는 아니다).
24. `server/lifecycle.rs:623`, `:635`: Service 계획에서 `port_override`를 쓰면 서비스는 원래 포트에 뜨는데 대기는 override 포트를 봐서 `NotReady`가 난다.
25. `cursor_h2.rs`: h2 경로에 `stream_total_timeout`이 없다. `proxy.rs:1144` 주석 「same request/response bounds … one IoLimits rule」과 어긋난다(기본 None이라 영향이 작다).
26. `server/lifecycle.rs:781-787`, `:1339` 시험의 `free_port()`가 bind 후 놓는 방식이라, 병렬 시험에서 드물게 흔들릴 수 있다.
27. 기존 시험 `config::tests::config_lock_serializes_concurrent_read_modify_write`(`config.rs:1842`, 이번 diff 밖의 잠금 코드)가 부하 중 한 번 실패했다. 계수 파일을 동시에 읽어 `parse().unwrap()` 실패가 났다(:1854). 평균 부하 31에서 core·server 전체 실행 1회 중 1회였고, 단독 30회·core 전체 6회는 모두 통과했다. 같은 프로세스 안 스레드끼리의 상호 배제가 부하에서 깨질 수 있다는 신호라 따로 원인을 볼 일이다. 자체 점검의 「483 통과/0 실패」는 한가한 기계 기준이다.

## 자체 점검(precheck) 대조
- 있음. 적힌 이웃·운영 장면·시험 이름은 사본에서 확인했다. `cargo test -p teamproxy-core -p teamproxy-server` 결과: core lib 179 중 178 통과(위 27번 부하 실패 1)이고 재실행에서는 179 통과, server lib·proxy_integration·audit_cursor·audit_cfg는 통과했다. 하드 제약(레거시 스크립트 0, `cargo tree`에 openssl·native-tls·aws-lc·ring 0, platform 밖 OS `#[cfg]` 0)도 맞다.
- 빠진 것: H1 우회 꼴(`%2f`+`..` 혼합)이 「우회 28가지」에 없다. M1 원격 enable 빈 본문, M3 exclude 재시도, M4 우회 진행 중 일반 요청 장면이 운영 장면 목록에 없다.

## 운영 상태 4가지
- ① 깔리는 순간 쌓인 상태:
  - **지적(M2)**: client(릴레이) 모드 풀은 곧바로 300초 헤더 제한을 탄다. 이 기계의 `teamclaude.json`이 client 모드다.
  - 확인함: host 없는 옛 설정 + 짧은 키는 시작 거부다(지시문 6번대로). 이 기계 설정은 127.0.0.1·35자라 영향이 없다.
  - 확인함: 기존 PBKDF2 해시는 처음부터 100_000회로 만들었다(`git log -S`, d08be37~). 새 최소값에도 깨지지 않는다.
  - 확인함: MetaPersister는 설정 파일이 없으면 만들지 않는다.
  - 낮음 3: 0.0.0.0 base URL을 쓰는 클라이언트는 403이 된다.
- ② 같은 길 두 번째:
  - 확인함: reload 슬롯 Drop 가드는 seq가 같을 때만 푼다(`reload_slot_guard_frees_the_slot_on_panic_and_cancel_but_not_a_newer_pass` 통과).
  - 확인함: 늦게 온 옛 토큰 401은 메모리 값으로 답한다.
  - 지적: 두 번 회전 뒤 저장(낮음 15), 실패 리프레시 반복(낮음 14).
- ③ 순서 반대:
  - **지적(M3·M4)**: 재시도·우회 요청이 drain 대기와 겹칠 때 풀이 멈추거나 옮겨 간다.
  - 확인함: 수동 전환·재평가 뒤 바쁜 계정 drain → 대기열 깨우기는 맞다.
- ④ 외부 서비스 가정:
  - 지적(낮음 12): cursor-agent deny 철자는 실제 도구로 확인하지 못했다.
  - 지적(낮음 7): Agy 업스트림 `/v1` 메서드 목록을 확인하지 못했다.
  - 확인함: 릴레이 허용 목록은 실제 CLI 소스(`statusline.rs:830`, `:860`)와 맞는다.
  - **지적(H1)**: url 크레이트의 `%2f` 비-디코딩 동작을 가정하지 않아 생긴 구멍이다(직접 재현).

## 범위 밖 수정
- 원 지시문의 「작업 중 찾은 버그」 표시가 붙은 범위 밖 파일 수정은 없다(바뀐 파일 24개 모두 지시문 「변경 파일 범위」 안).

## 재현·정리
- 재현용 임시 크레이트: `/home/ciner/.hctmp.noindex/j0RrMw/relayprobe.gwXV`(작업 트리 밖, timeout으로 실행해 모두 종료됨). 빌드 산출물: `/home/ciner/.hctmp.noindex/j0RrMw/target-audit`.
- 남은 재현 프로세스 없음(`pgrep` 확인).

```hc-findings
높음	crates/teamproxy-server/src/remote.rs:882	릴레이 제어면 차단이 %2f+.. 혼합 경로로 우회되어 원격 토큰을 단 /teamproxy/reload·accounts/use·byok 요청이 나감
중간	crates/teamproxy-server/src/proxy.rs:2363	원격 Serve byok/enable·rotate가 BYOK 키 평문을 돌려줘 status null 처리가 무력함
중간	crates/teamproxy-server/src/remote.rs:55	릴레이 응답 헤더 300초 제한이 Codex 연속 대기 기본 15분과 충돌해 원격 클라이언트가 5분에 504
중간	crates/teamproxy-core/src/account_manager.rs:4400	Codex single_active에서 exclude 재시도 하나가 current_index를 옮겨 풀 전체가 drain 대기·이동
중간	crates/teamproxy-core/src/account_manager.rs:4470	Codex single_active에서 모델 우회 요청 진행 중 일반 요청이 막혀 풀 전체가 멈춤
낮음	crates/teamproxy-server/src/proxy.rs:2575	Bearer 해석·Host 판정 규칙이 여러 벌이고 서로 다름
낮음	crates/teamproxy-server/src/proxy.rs:1337	루프백 Host 펜스가 맞는 프록시 키 요청도 막음(Docker host.docker.internal 추정)
낮음	crates/teamproxy-server/src/proxy.rs:1476	0.0.0.0·localhost.·127.0.0.2 Host가 403 — 기존 base URL 설정이 깨짐(착지 안내 필요)
낮음	crates/teamproxy-gui/src/backend.rs:2897	원격 BYOK 옵션·shared 명령이 403 — GUI·CLI 안내 필요(후속 레인)
낮음	crates/teamproxy-core/src/byok.rs:621	PBKDF2 슬롯 포화 시 즉시 429, 성공 인증 미기억
낮음	crates/teamproxy-core/src/byok.rs:1112	Agy RPC 허용 목록(대소문자 무시)과 is_agy_inference_path(정확 비교) 불일치
낮음	crates/teamproxy-core/src/byok.rs:1118	Agy BYOK /v1/* 전체 개방(업스트림 목록 미확인, 추정)
낮음	crates/teamproxy-core/src/config.rs:657	루프백 바인드 판정과 서버 바인드 해석이 두 벌
낮음	crates/teamproxy-core/src/config.rs:1328	authorization/cookie 가림이 줄 끝까지 진단 문구를 지움
낮음	crates/teamproxy-core/src/providers/gateway.rs:247	%2f 무조건 거부로 슬래시 인코딩 모델 ID 조회 400
낮음	crates/teamproxy-core/src/providers/mod.rs:242	state 불일치 콜백 후 최대 600초 대기, 안내 문구 없음
낮음	crates/teamproxy-core/src/providers/cursor.rs:586	cursor-agent deny 항목 철자 실제 도구로 미확인(추정)
낮음	crates/teamproxy-core/src/account_manager.rs:4379	재평가가 exclude를 무시
낮음	crates/teamproxy-core/src/account_manager.rs:2474	실패 리프레시 뒤 대기자마다 네트워크 리프레시 반복
낮음	crates/teamproxy-server/src/proxy.rs:567	save_once 선제 검사로 두 번 회전 시 CAS 연쇄가 깨져 옛 토큰 재채택 가능
낮음	crates/teamproxy-server/src/warmup.rs:1497	종료가 시작 측정 태스크를 시간 제한 없이 기다림
낮음	crates/teamproxy-core/src/account_manager.rs:2430	제거된 계정의 refresh_lock·reset_credit_flight 항목 재생성
낮음	crates/teamproxy-core/src/account_manager.rs:3099	import_quota_snapshot 매칭이 순서에 좌우됨
낮음	crates/teamproxy-server/src/lifecycle.rs:631	Service·Legacy 재시작 준비 판정이 옛 서버와 새 서버를 구분 못 함(후속 레인 사용 전 수정)
낮음	crates/teamproxy-server/src/lifecycle.rs:739	SIGHUP 직전 신원 재검증 없음
낮음	crates/teamproxy-server/src/lifecycle.rs:305	probe가 .server.json 포트와 요청 포트 일치를 안 봐 검증 안 된 holder에 키 전송 가능
낮음	crates/teamproxy-core/src/app_json.rs:194	offline_subscription_error_reason에 풀 조건 없음
낮음	crates/teamproxy-core/src/lifecycle.rs:28	multicall_command_needle이 pool 무관 "team"
낮음	crates/teamproxy-server/src/lifecycle.rs:623	Service 계획에서 port_override 시 NotReady 오보
낮음	crates/teamproxy-server/src/cursor_h2.rs:1	h2 경로에 stream_total_timeout 미적용(주석과 불일치)
낮음	crates/teamproxy-server/src/lifecycle.rs:781	시험 free_port가 bind 후 놓기 방식
낮음	crates/teamproxy-core/src/config.rs:1842	기존 config_lock 동시성 시험이 부하 중 1회 실패(diff 밖 잠금 코드)
```
