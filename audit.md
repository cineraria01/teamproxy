# 감사 tp-gateway-routes — 095fa400ddcbe0ccfc138981a6e00147fb4d465b (1차)

판정: 높음 0 · 중간 0 · 낮음 3. 지휘 지시는 없었다(빈 칸). 모델: Opus 5.6(`claude-opus-5-6`). 추론 설정값은 확인하지 못했다.

## 지적

### 낮음 1 — `/v1` 없이 온 영상 요청은 채팅 서버로 간다
- 자리: `crates/teamproxy-core/src/account_manager.rs:4944` (`claimed_lane`)
- 무엇이: 게이트웨이는 계정 Base URL이 `/v1`로 끝나면 `/videos`와 `/v1/videos`를 같은 상류 주소로 만든다(`join_gateway_upstream_url`). 경로 규칙은 받은 경로 글자만 보므로 `/videos`는 접두 `/v1/videos`에 안 맞아 접두 없는 계정으로 간다.
- 근거(임시 사본의 탐침): `POST /videos` → 200 `{"from":"chat"}`, 채팅 서버가 받은 경로 `/v1/videos`, 영상 서버 0건.
- 낮음인 까닭: 원 지시문이 「요청 경로」로 비교하라고 했고, `teamgateway env`가 주는 `OPENAI_BASE_URL`은 `/v1`로 끝나 보통은 만나지 않는다. 클라이언트 주소에 `/v1`을 빼먹었을 때만 난다.
- 방향: 등록할 때 `--route /v1/videos --route /videos`를 함께 주거나, README에 한 줄 적는다.

### 낮음 2 — 손으로 잘못 적은 접두는 조용히 버려지고, 그 계정이 모든 경로에 열린다
- 자리: `crates/teamproxy-core/src/providers/gateway.rs:261` (`effective_route_prefixes`)
- 무엇이: 설정 파일의 접두를 해석하지 못하면 목록에서 빠진다. 남은 것이 없으면 보통 계정이 되어 채팅을 받는다. 경고도 없다.
- 근거(탐침): 영상 계정(우선순위 1)의 `routePrefixes`가 `["/v1/videos%2F"]`·`["/v1/videos;x"]`·`["/v1/videos#a"]`일 때 `POST /v1/chat/completions`가 셋 다 영상 서버로 갔다.
- 낮음인 까닭: CLI `--route`는 이런 값을 종료 2로 거절한다. 설정 파일을 손으로 고칠 때만 난다.
- 방향: 빈 글자가 아닌데 해석하지 못한 접두가 있으면 경고를 남기고, 그 계정은 보통 요청에서 뺀다.

### 낮음 3 — `teamgateway run`·`env`의 기본 모델이 경로 계정에서 나올 수 있다
- 자리: `crates/teamproxy-cli/src/commands.rs:2271`, 같은 규칙 `:4079`
- 무엇이: 켜진 첫 계정의 `defaultModel`을 `TEAMGATEWAY_DEFAULT_MODEL`로 내보낸다. 경로 계정을 거르지 않는다. 자체 점검의 이웃 표에도 이 자리가 없다.
- 근거: 영상 계정(`video-model`)이 첫째, 채팅 계정(`chat-model`)이 둘째인 임시 설정에서 `teamproxy gateway env` → `TEAMGATEWAY_DEFAULT_MODEL='video-model'`. `run`은 같은 코드를 읽기로만 확인했다.
- 낮음인 까닭: 영상 계정이 첫 자리이거나 앞 계정이 꺼졌을 때만 난다. 요청이 다른 서버로 새지는 않는다. 레인 보고의 등록 명령은 계정을 목록 끝에 붙이고 `--model`도 없다.
- 방향: 두 자리 모두 접두가 있는 계정을 건너뛴다.

## 확인한 것
- 고치기 전 코드: origin/main 사본에 새 `gateway_routes.rs`를 넣고 따로 된 빌드 폴더로 돌려 9개 중 7개 실패, 2개 통과(항목 없음·multipart). 레인 보고와 같다.
- 이 커밋에서 돌린 시험: `gateway_routes` 9개, `teamproxy-core --lib` 601개, `teamproxy-server` 전체, CLI `cli_integration`의 gateway 5개, GUI 저장 시험 1개. 실패 0 · 무시 0.
- 자체 점검 파일이 있고, 이웃 표의 요청 루프·현재 계정 쪽 항목은 코드와 맞는다. 빠진 것은 낮음 3이다.
- 할 일 2·3(코드): 게이트웨이 요청 루프의 「남은 계정이 있나·왜 없나」 물음이 모두 같은 경로를 쓴다. `reset_exclusions`·`all_tried`·모델 폴백·continuity가 다른 종류 계정을 되살리지 않는다. 줄 서 있는 요청도 경로를 들고 있다.
- 할 일 4(코드·시험): 현재 계정을 고르는 자리(`select_best`·`recover_soonest`·수동 선택·시작)가 경로 계정을 뺀다. 옛 스냅숏이 경로 계정을 가리켜도 상태의 `currentAccount`에는 나오지 않는다.
- 할 일 6(코드): 게이트웨이 풀의 재기는 OpenRouter 계정의 키 조회뿐이다. custom 영상 계정에는 아무것도 보내지 않는다.
- 지시문과 다른 점 하나: 할 일 2는 「켜진 계정」의 접두라고 했는데, 꺼진 계정의 접두도 경로를 차지한다. 할 일 3(꺼져도 새지 않게)과 맞추려면 이쪽이 맞고, 레인이 결정으로 적었다. 지적하지 않는다.
- 새 의존성·`#[allow]`·`#[ignore]`·고정 sleep 추가 없음.
- 401 두 번째 증거로 계정을 세우는 판정(`has_other_available_by_id`)은 접두가 서로 다른 경로 계정끼리도 대신할 수 있다고 센다. 읽기로만 봤다. 같은 요청을 다른 계정이 받아 준 뒤에만 판정하므로 지적하지 않는다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함 — 항목이 없는 설정은 전과 같다(`accounts_without_prefixes_share_every_path`). 옛 스냅숏이 경로 계정을 현재로 되살리지 않는다(`route_prefixes_follow_the_config_and_give_up_the_current_place`).
- ② 두 번째: 확인함 — 번갈아 네 번 보내도 현재 계정이 그대로다(`video_requests_leave_the_account_in_use_alone`). 설정에 넣었다 빼도 따라간다.
- ③ 순서 반대: 새 판이 뜨기 전에 등록하면 옛 서버는 항목을 모르고 경로를 섞는다. 옛 코드에서 새 시험이 실패한 것이 그 모습이다. 레인 보고가 「서버를 새 판으로 바꾼 뒤에 등록한다」고 적었다. 등록하는 사람이 지켜야 한다.
- ④ 바깥 가정: 못 봄 — 실제 영상 서버(지휘 맥 127.0.0.1:8940)의 경로와 답 크기. 레인도 이 워커에서 닿지 않아 못 봤다고 적었다.

## 못 봄
- 저장소 전체 검증과 clippy는 돌리지 않았다(전체 검증은 감사 규칙이 금지). 레인의 1,823개 통과는 보고로만 봤다.
- 30·60·64MiB 답의 실측은 다시 하지 않았다. 기본 한도 64MiB는 코드에서 확인했다(`crates/teamproxy-server/src/proxy.rs:136`).

```hc-findings
낮음	crates/teamproxy-core/src/account_manager.rs:4944	/v1 없이 온 /videos 요청은 접두에 안 맞아 채팅 서버로 간다
낮음	crates/teamproxy-core/src/providers/gateway.rs:261	설정 파일의 잘못된 접두는 경고 없이 버려져 그 계정이 모든 경로에 열린다
낮음	crates/teamproxy-cli/src/commands.rs:2271	run·env의 기본 모델이 경로 계정의 defaultModel에서 나올 수 있다
```
