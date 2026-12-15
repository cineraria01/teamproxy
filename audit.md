# 감사 atq34qo-krlh18 — tp-version-2-0-31 @ cf2d5bafbf1bcf28eee484cf63bd031b1961bbd4 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 0** — 착지해도 된다.

## 범위
- `git diff origin/main...cf2d5ba` = `Cargo.toml` 1줄, `Cargo.lock` 7줄 (+8/−8). 원 지시문이 정한 모양(직전 판 커밋 `4f68f0c`와 같은 `+8/−8`)과 똑같다.
- 커밋의 부모는 `97cdb05`(지금 `origin/main` 끝, 선행 `tp-relay-default` 착지분)다. 지시문의 「선행 착지 위에서 시작」을 지켰다.
- 커밋 제목 `chore(release): bump teamproxy version to v2.0.31`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` — 지시문대로.

## 확인한 것
1. **Cargo.lock 변경은 워크스페이스 7개 판뿐**: diff에서 바뀐 줄 14개가 모두 `version =` 줄이다(teamproxy-cli·core·gui·platform·server·testkit·xtask). `checksum`·`source`나 외부 크레이트 판은 0줄 바뀌었다.
2. **판이 맞는지**: 읽기 사본(HEAD cf2d5ba)에서 `cargo metadata --locked --offline --no-deps`를 돌리면 7개 패키지가 모두 `2.0.31`이고 종료 코드는 0이다. 레인이 만든 `target/debug/teamproxy --version`도 `teamproxy 2.0.31`을 낸다.
   - 참고: `--no-deps` 없이 `--offline`으로 돌리면 `android-activity v0.6.1` 내려받기에서 실패한다. `origin/main` 사본에서도 똑같이 실패하므로 이번 변경과 상관없는 오프라인 캐시 문제다. 잠금 파일이 맞지 않다는 오류는 아니다.
3. **판을 쓰는 곳**: `updater.rs` `CURRENT_VERSION`, `backend.rs` `APP_VERSION`, `proxy.rs` `TEAMPROXY_VERSION`, `xtask/package.rs` `VERSION`, `gemini_mcp/{rpc,relay}.rs`는 모두 `env!("CARGO_PKG_VERSION")`로 판을 읽는다. 그래서 따로 고칠 곳이 없다. 자체 점검 내용과 일치한다.
4. **남은 `2.0.30` 문자열 5줄**(`commands.rs:6518,6528`, `auto_update.rs:178`, `state.rs:5337,5343`): 모두 `heldUpdateVersion`이라는 설정값이 그대로 보존되는지 보는 시험 자료다. 현재 판과 비교하지 않으므로 고치지 않는 것이 맞다. 지시문도 다른 파일 수정을 금지한다.
5. **자체 점검** `tp-version-2-0-31.precheck.md`가 있다. 적힌 diff 모양, 자리별 「안 고쳐도 됨」 판단, 바이너리 판 출력을 위 1–4로 다시 확인했고 모두 사실이었다. 레인이 전체 검증 1회 통과를 보고했으므로 감사에서는 전체 검증을 다시 돌리지 않았다(환경 규칙).
6. **금지 사항**: 태그 `v2.0.31`은 로컬에도 원격에도 없다. 릴리스·배포·문서도 건드리지 않았다. 작업 트리에 커밋 안 된 변경이 없다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태 — 확인함: 이미 설치된 2.0.30 바이너리가 있어도 이 커밋은 소스의 판 번호만 바꾼다. 업그레이드 감지(`upgrade_watcher`)는 배포 워커가 새 바이너리를 깐 뒤에야 움직인다. 사용자 설정에 `heldUpdateVersion: "2.0.30"`이 있으면 그 판만 보류되고 2.0.31은 정상으로 제안된다. 의도한 대로다.
- ② 두 번째 실행 — 확인함: 자체 점검에서 `cargo update --workspace --offline`를 다시 돌렸을 때 `Locking 0 packages`로 바뀐 것이 없었다(멱등).
- ③ 순서가 반대일 때 — 확인함: 부모 커밋이 지금 `origin/main` 끝이라 지금은 rebase할 것이 없다. 다른 커밋이 먼저 들어오면 `Cargo.lock`에서 충돌할 수 있지만, 병합기의 rebase·검증 과정이 처리한다. 태그는 아직 없으므로 태그 순서가 꼬일 일도 없다.
- ④ 외부 서비스 가정 — 해당 없음: 이 커밋은 GitHub 같은 외부 서비스의 동작을 가정하지 않는다. 태그 달기와 공개는 배포 워커가 맡는다.

## 참고 (지적 아님)
- 레인 자체 점검에 따르면 1차 검증에서 기존 시험 `cursor_http1_agent_stream_first_frame_exhaustion_fails_over`가 경합으로 한 번 실패(`left: 3, right: 2`)했고, 다시 돌리니 통과했다. 이번 diff 범위 밖에 이미 있던 간헐 실패다. 착지할 때 병합기 검증에서 다시 나올 수 있다.

```hc-findings
```
