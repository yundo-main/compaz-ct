# 강의도구 앱 시제품 (Rust + Tauri)

`web/`의 강의 화면을 앱 안에 넣고 강의 서버에 연결한다. 화면을 따로 만들지 않는다.
화면이 앱 안에 있어서, 브라우저와 달리 서버가 `http://IP` 주소여도 카메라·화면 공유를 쓸 수 있다.

```text
app-rs/
├── ui/connect.html          # 첫 화면: 서버 주소 입력, 최근 주소 3개
└── src-tauri/
    ├── Info.plist           # Mac 카메라·마이크·내부망 사용 안내문
    ├── capabilities/        # 첫 화면만 앱 기능을 부를 수 있다
    └── src/
        ├── lib.rs           # 창 열기, 주소 확인, 권한·내려받기·새 창 처리
        └── check.rs         # 이 컴퓨터에서 되는 기능 점검
```

## 실행

```bash
cargo run --manifest-path app-rs/src-tauri/Cargo.toml
cargo run --manifest-path app-rs/src-tauri/Cargo.toml -- --check http://localhost:8765   # 차례로 점검하고 결과를 출력
cargo test --manifest-path app-rs/src-tauri/Cargo.toml
```

점검은 첫 화면의 **이 컴퓨터에서 되는 기능 점검**으로도 할 수 있다. 클립보드 점검은 지금 복사해 둔 내용을 바꾼다.

## 새 버전 내기

1. [CHANGELOG.md](../CHANGELOG.md) 맨 위에 `## [0.2.0] - 날짜`와 바뀐 내용을 적는다. 다운로드 페이지에 그대로 나온다.
2. 나머지 변경을 모두 커밋하고 `scripts/release.sh 0.2.0`을 실행한다. 번호는 `Cargo.toml` 한 곳에서만 관리한다.
3. GitHub가 Mac·Windows·리눅스용 설치 파일을 만들어 공개하고, [다운로드 페이지](https://yundo-main.github.io/compaz-ct/)를 새로 고친다.

공개하지 않고 만들어 보기만 하려면 GitHub의 Actions에서 **앱 배포**를 직접 실행한다. 이미 공개한 버전은 고치지 말고 번호를 올려 새로 낸다.

이 컴퓨터에서 설치 파일 만들기: `cd app-rs/src-tauri && npx @tauri-apps/cli@2.13.1 build`

## 화면을 고쳤을 때

`web/index.html`, `web/replay.html`은 앱을 빌드할 때 함께 들어간다. 화면을 고치면 서버와 앱을 **둘 다** 새로 빌드하고, 앱을 새로 나눠 줘야 한다. 화면을 고칠 때 지킬 것:

- 서버에 요청할 때는 주소 앞에 `SV`(강의 서버 주소)를 붙인다. 앱에서는 화면과 서버의 주소가 다르다.
- 태그에 `onclick="…"`을 적지 않는다. 앱의 보안 정책(CSP)이 막는다.

서버는 앱 화면의 주소(`tauri://localhost`, `http(s)://tauri.localhost`)에서 오는 요청만 허용한다(`server-rs/src/lib.rs`의 `allow_app`).

## 확인한 결과 (2026-12-25, macOS 27.2)

서버를 `http://IP` 주소로 연 상태에서 확인했다.

- 앱에서 보낸 영상을 Chrome에서, Chrome에서 보낸 영상을 앱에서 보기(시험용 그림), 퀴즈 답하기, 파일 올리기·내려받기, CSV 저장, 다시보기 새 창
- 강의 화면이 앱 기능을 부르거나 다른 사이트로 옮겨 가지 못하는 것
- 화면 공유에 컴퓨터 소리는 들어가지 않는다.

아직 확인하지 못한 것: 서버가 아닌 다른 컴퓨터, Windows, 리눅스. 개발자 서명이 없어서 처음 열 때 운영체제가 경고한다.

## 보안

- 앱 기능은 첫 화면만 부를 수 있다. 강의 화면은 불러도 거절된다.
- 강의 화면은 앱 안의 화면과 서버의 파일 내려받기 말고는 옮겨 가지 않는다. 바깥 링크(https)는 평소 쓰는 브라우저로 연다.
- `http://IP`로 연결하면 비밀번호와 대화가 암호화되지 않는다. 믿을 수 있는 내부망에서만 쓴다.
