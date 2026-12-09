# 감사 atps28n-cjk2hz — teamproxy-macos-dedup @ 2eade465c5636e2dba9d0f88e201745a745bf344

- 범위: `git diff origin/main...2eade46` = `crates/xtask/src/package.rs` 한 파일(+215/−30). 지시문의 「위 파일 외 수정 금지」를 지켰다.
- 판정 요약: 높음 0 · 중간 0 · 낮음 2 — 착지해도 된다.

## 자체 점검(precheck) 대조
- `package_macos` 호출자가 `crates/xtask/src/main.rs:41` 하나뿐 — 사실(직접 읽음).
- `dmg-stage`·`TeamProxy.app` 문자열이 `package.rs` 밖에 없음 — 사실(`git grep` 0건. `docs/install/APP-INSTALL.md`의 `dist/`는 옛 node 스크립트 안내로 이 변경과 무관).
- 시험 이름 4개와 장면 대응 — 사실. 이 감사 사본에서 `cargo test -p xtask` → **6 passed / 0 failed**.
- 바깥 가정(lsregister 실측 못 함)을 솔직히 적었다 — 아래 낮음 1로 이어받는다.
- 전체 검증 112 passed는 개인 설정 규칙대로 다시 돌리지 않았다.

## 돌린 것 (감사 사본 `/home/ciner/.hctmp.noindex/YRHXXA/rc`, HEAD=2eade46)
- `cargo test -p xtask` → 6 passed (`dmg_stage_dir_is_excluded_from_spotlight`, `stage_guard_recreates_empty_dir_and_cleans_up_on_drop`, `stage_guard_cleans_up_when_a_later_step_fails`, `discard_local_app_bundle_unregisters_then_deletes_and_keeps_dmg` + 기존 2개)
- `cargo clippy -p xtask --all-targets -- -D warnings` → 경고 0
- `cargo check -p xtask --target x86_64-pc-windows-msvc` → 통과 (`#[cfg(not(test))]` 쪽 실제 lsregister 함수·상수가 비맥 대상에서도 dead_code 없이 컴파일됨)
- 옛 코드 실패 확인: `git show origin/main:crates/xtask/src/package.rs`에 `dmg_stage_dir`·`StageDirGuard`·`discard_local_app_bundle`·`noindex`가 0건 → 새 시험 4개는 옛 코드에서 컴파일부터 실패한다. 옛 코드는 `dist/.dmg-stage`(색인 대상)를 쓰고, `hdiutil` 실패(`?`) 때 `remove_dir_all(&stage_dir)`(옛 281줄)에 닿지 못해 스테이징 사본을 남겼다 — 고침이 맞다.
- 띄운 상주 프로세스 없음(cargo만, 모두 종료).

## 코드 확인
- 지시문 1-①: 스테이징 폴더 `.dmg-stage.noindex` — `DMG_STAGE_DIR_NAME`(package.rs:124), 옛 `.dmg-stage` 잔여물도 347줄에서 지운다. 충족.
- 1-②: `hdiutil create` 블록이 끝난 뒤(383줄) `discard_local_app_bundle(&app_dir)` — 서명·공증 여부와 무관하게 DMG 완성 직후, 실패는 경고만. `lsregister`는 `#[cfg(not(test))]` 가드, 시험 빌드는 thread_local 기록 대역. 충족.
- 1-③: `StageDirGuard`의 `Drop`이 `?` 오류 경로까지 스테이징 폴더를 지운다(시험으로 확인). 충족.
- `ditto`·`create_multicall_link`·`hdiutil` 인자는 옛 코드와 같은 값(경로만 guard 경유). `&stage.path().to_string_lossy()` 임시값은 문장 끝까지 살아 있어 문제없다.
- 뒤 단계 영향: DMG 서명·`notarytool`·`stapler`·`spctl`·`generate_checksums`·`staple_macos`는 모두 DMG 파일만 쓰고 `dist/TeamProxy.app`을 쓰지 않는다(읽음). `generate_checksums`는 파일만 세므로 앱 폴더가 없어도 결과가 같다.
- CLAUDE.md 제약 3: 새 cfg는 `test`/`not(test)`뿐이라 OS cfg 규칙과 충돌 없음. 맥 전용 도구를 xtask에서 직접 부르는 것은 기존 `hdiutil`·`codesign`·`ditto`와 같은 자리·같은 런타임 가드(`platform_name() != "macos"` → bail) 패턴이다.
- 시험 격리: 임시 폴더는 `temp_dir()/xtask-<태그>-test-<pid>`로 시험마다 다르고 끝에 지운다. thread_local이라 병렬 시험끼리 기록이 섞이지 않는다. 호스트 lsregister는 시험에서 불리지 않는다.

## 운영 상태 네 줄
- ① 이미 쌓인 상태: 옛 `dist/.dmg-stage` → 347줄이 지움(오류 무시). 남은 `dist/.dmg-stage.noindex` → `StageDirGuard::create`가 비우고 다시 만듦(시험 `stage_guard_recreates_empty_dir_and_cleans_up_on_drop`). 옛 `dist/TeamProxy.app` → 기존 244줄이 시작 때 지움. 확인함.
- ② 두 번째 실행: 이미 지워진 앱에 `discard_local_app_bundle` 재호출 무해(시험 후반부), DMG는 기존 삭제 + `-ov`. 확인함.
- ③ 순서 반대: 병합기·루프와 무관한 빌드 도구. 공증이 실패해도 앱 번들은 이미 지워졌지만 공증·staple 대상은 DMG뿐이라 영향 없음(`staple-macos`도 DMG만 씀). 확인함.
- ④ 외부 도구 가정: `lsregister` 경로와 `-u <경로>` 동작 — 맥에서 실측 안 됨 → 낮음 1. 가정이 틀려도 핵심 효과(앱 폴더 삭제)는 lsregister에 기대지 않아 중간이 아닌 낮음으로 매겼다.

## 지적

### 낮음 1 — `crates/xtask/src/package.rs:127`·`:169` lsregister 동작 맥 실측 없음
- 무엇: `LSREGISTER` 경로와 `-u <경로>`가 그 경로의 등록만 지우는지, 등록 안 된 스테이징 사본(`Drop`에서 매번 호출, 156줄)에 대해 0으로 끝나는지 맥에서 한 번도 돌려 보지 않았다. 레인 기계(리눅스)에서 맥으로 닿지 못했다고 precheck에 적혀 있다.
- 근거: 시험 대역은 「요청을 보냈다」만 기록하고 실제 도구 출력은 흉내 내지 않는다. 다만 실패해도 경고만 내고(빌드 안 깨짐), 핵심 효과(앱 폴더 삭제 → Spotlight에서 사라짐)는 lsregister에 기대지 않으므로 가정이 틀려도 목표는 이뤄진다. 나쁜 경우는 매 빌드 경고 한 줄이 더 찍히는 정도.
- 고치는 방향: 다음 맥 릴리스 때 `cargo xtask package-macos` 한 번의 출력에서 「LaunchServices 등록 해제」 줄과 경고 유무, `mdfind -name TeamProxy.app` 결과(= `/Applications`만)를 보고 확인. 경고가 매번 나면 스테이징 사본 쪽 호출만 빼면 된다(`.noindex`라 등록 해제가 필요 없을 수 있다).

### 낮음 2 — `crates/xtask/src/package.rs:352`~`:378` 패키징이 중간에 실패하면 `dist/TeamProxy.app`은 남는다
- 무엇: `ditto`·`hdiutil`·(앞의) `codesign`이 실패하면 `?`로 빠져나가 383줄 `discard_local_app_bundle`에 닿지 않는다. 그 경우 색인되는 `dist/` 아래 앱이 남아 Spotlight 중복이 다시 보일 수 있다.
- 근거: 코드 흐름. 지시문은 「DMG 완성 뒤 삭제」와 「오류 때 스테이징 폴더 정리」만 요구했으므로 지시문 위반은 아니고, 다음 성공 빌드가 244줄에서 지운다.
- 고치는 방향(필요하면 나중에): 실패 경로에서도 앱 번들을 버리거나, 조립 위치 자체를 `dist/TeamProxy.app` 대신 `.noindex` 폴더 아래로 옮기는 쪽이 구조적으로 깔끔하다.

```hc-findings
낮음	crates/xtask/src/package.rs:127	lsregister 경로·-u 동작과 스테이징 사본 호출 결과를 맥에서 실측하지 않음
낮음	crates/xtask/src/package.rs:352	ditto·hdiutil 등 중간 실패 시 dist/TeamProxy.app이 남아 Spotlight 중복 가능
```
