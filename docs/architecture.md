# 전체 구조와 데이터베이스

프로그램이 어떻게 나뉘고 서로 무엇을 주고받는지, 데이터가 어디에 남는지를 한눈에 보는 문서다.
메시지와 API의 자세한 규약은 [server-api.md](server-api.md), 바꾼 이유는 [devlog.md](devlog.md)를 본다.

## 프로그램

```text
브라우저 (web/)  ── HTTP·WebSocket :8765 ──▶ 강의 서버 (server-rs/) ── SQLite (server/data/lecture.db)
 강의자·수강생                                  │  ├─ 파일: 녹화 기록, 첨부
      │                                         │  ├─ 디스코드 봇 연결 (discord.rs)
      │                                         │  ├─ YouTube 송출 (restream-rs) ── ffmpeg ──▶ YouTube
      │                                         │  └─ 화면 그림판 실행 (paint-rs, 서버 PC에서만)
      │                                  인증 요청 ▲
      └── 영상 WHIP/WHEP :8889 ─────────▶ MediaMTX ── 영상 저장 ──▶ 다시보기 재생 :9996
                                             └── RTSP :8554 ──▶ ffmpeg
```

| 폴더 | 맡는 일 |
|---|---|
| `web/` | 화면. `index.html`(강의), `replay.html`(다시보기). 서버를 빌드할 때 실행 파일에 들어간다 |
| `server-rs/` | 로그인, 실시간 메시지, 기록, 파일, MediaMTX 인증 |
| `restream-rs/` | YouTube 송출. 평소에는 강의 서버 안에서 돌고, 따로 켤 수도 있다 |
| `paint-rs/` | 그림판 앱과 화면 그림판(Tauri) |
| `app-rs/` | 강의도구 앱 시제품(Tauri). `web/` 화면을 앱 안에 넣어 서버에 연결한다 |
| `server/mediamtx.yml` | 영상 서버 설정 |
| `scripts/` | 실행·종료. `*.sh`는 Mac·리눅스, `*.ps1`은 Windows |
| `legacy/` | 예전 Python 코드(보관용) |

## 포트

| 포트 | 쓰는 곳 | 다른 PC에서 접속 |
|---|---|---|
| 8765/tcp | 강의 서버(화면, API, WebSocket) | 필요 |
| 8443/tcp | 같은 서버의 HTTPS. 영상 연결(`/media`)과 다시보기(`/playback`)를 영상 서버에 전달 | HTTPS를 쓰면 필요 |
| 8889/tcp, 8189/udp·tcp | 영상 송출·시청(WebRTC) | 필요 |
| 9996/tcp | 녹화 영상 재생 | 필요(다시보기) |
| 8554/tcp | 영상 읽기(RTSP) | 송출 서버를 다른 컴퓨터에 둘 때만 |

## 데이터가 남는 곳

| 위치 | 내용 | 지워지는 때 |
|---|---|---|
| `server/data/lecture.db` | 계정, 수업 기록, 설정(스트림 키·봇 토큰) | 지우지 않음 |
| `server/recordings/{방}/*.jsonl` | 녹화한 판서·퀴즈·질문의 시각별 기록 | 지우지 않음 |
| `recordings/` (MediaMTX) | 녹화 영상 | 30일 뒤 자동 |
| `server/uploads/{방}/` | 채팅 첨부 파일 | 지우지 않음 |
| `server/chatlogs/{방}/webhook.json` | 채팅 웹훅 설정(같은 폴더의 예전 기록은 DB로 복사한 원본) | 지우지 않음 |
| 서버 메모리 | 지금 수업의 판서, 진행 중인 퀴즈, 화면 역할, **클립보드** | 서버를 끌 때. 클립보드는 그 사람의 컴퓨터가 모두 나갈 때 |

백업은 서버를 끈 뒤 `server/` 폴더와 `recordings/`를 복사한다.

## 데이터베이스 (SQLite)

서버를 켤 때 표가 없으면 만든다. 시각은 모두 1970년부터의 밀리초다. 표를 만드는 코드는 `accounts.rs`와 `records.rs`의 `SCHEMA`에 있다.

```text
accounts ──┐ (account)
           ├─▶ visits ──▶ lessons ◀── messages · questions · polls · recordings · files
           │   (출석)      (수업)       lesson 칸이 비면 수업 밖에서 생긴 기록
meta       설정값
discord_links  강의실 ↔ 디스코드 채널
```

| 표 | 한 줄의 뜻 | 주요 칸 |
|---|---|---|
| `accounts` | 계정 | `id`, `name`, `name_key`(중복 확인용 이름), `pw`(Argon2id 해시), `role`, `status`(pending/active/blocked), `temp`(임시 비밀번호), `ver`(올리면 이전 로그인이 모두 풀림) |
| `meta` | 설정 | `key`, `value`. 서명용 비밀키, `discord:token`, `yt:{아이디}`(스트림 키), `import:…`(옛 파일을 복사했다는 표시) |
| `lessons` | 수업 한 번 | `room`, `started`, `seen`(30초마다 갱신), `ended` |
| `visits` | 한 번 들어왔다 나감 | `lesson`, `account`, `name`, `role`, `joined`, `left`. 여러 화면으로 겹친 시간은 조회할 때 합친다 |
| `messages` | 채팅·귓속말 | `room`, `lesson`, `at`, `name`, `body`, `dm_to`(귓속말 상대), `extra`(첨부, 디스코드 표시) |
| `questions` | 질문 | `name`, `body`, `done` |
| `polls` | 끝난 퀴즈·설문 | `kind`, `data`(질문, 선택지, 집계). 익명 설문은 누가 골랐는지 넣지 않는다 |
| `recordings` | 녹화 목록 | `room`, `file`, `lesson`, `started`, `ms` |
| `files` | 첨부 목록 | `id`, `name`, `size`, `by_name` |
| `discord_links` | 가져올 채널 | `room`, `channel` |

## 설치형 앱을 만들 때를 위한 원칙

나중에 Rust(Tauri) 앱 버전을 만들 수 있도록 지금부터 지키는 것들이다.

- 화면과 서버는 문서에 적은 API와 WebSocket 메시지로만 이야기한다. 앱도 같은 서버를 쓴다.
- 브라우저가 막는 기능은 한곳에 모은다. 클립보드 읽기·쓰기는 `web/index.html`의 `CB` 하나만 바꾸면 된다.
- 운영체제 전용 명령에 기대지 않는다. 필요하면 Windows·Mac·리눅스 세 가지를 함께 준비한다.
