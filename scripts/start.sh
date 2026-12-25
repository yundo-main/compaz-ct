#!/usr/bin/env bash
# Mac·Linux: 강의도구 서버 + MediaMTX를 백그라운드로 실행한다. 종료: scripts/stop.sh (Windows는 scripts/start.ps1)
# 환경변수(PORT, TEACHER_PASSWORD 등)는 그대로 서버에 전달된다. 기본 HOST=0.0.0.0(다른 PC 접속 허용).
set -euo pipefail
cd "$(dirname "$0")/.."
RUN="$HOME/.cache/yundo-ct-run"   # PID·로그는 Google Drive 밖에 둔다
mkdir -p "$RUN"

alive() { [ -f "$1" ] && kill -0 "$(cat "$1")" 2>/dev/null; }
if alive "$RUN/server.pid" || alive "$RUN/mediamtx.pid"; then
  echo "이미 실행 중입니다. 먼저 scripts/stop.sh 를 실행하세요."; exit 1
fi
case "$(uname -s)" in
  Darwin) HOW_MTX="brew install mediamtx"; HOW_FF="brew install ffmpeg"
          IP=$(ipconfig getifaddr en0 2>/dev/null || ipconfig getifaddr en1 2>/dev/null || true) ;;
  *)      HOW_MTX="https://github.com/bluenviron/mediamtx/releases 에서 받아 /usr/local/bin 에 두세요"; HOW_FF="sudo apt install ffmpeg"
          IP=$(ip route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' || true) ;;
esac
command -v mediamtx >/dev/null || { echo "mediamtx가 없습니다: $HOW_MTX"; exit 1; }
command -v cargo >/dev/null || { echo "Rust가 없습니다: https://rustup.rs"; exit 1; }
command -v "${FFMPEG:-ffmpeg}" >/dev/null || echo "ffmpeg가 없어 YouTube 송출만 쓸 수 없습니다: $HOW_FF"
# 영상 서버가 다른 PC에 알려 줄 주소. IP가 바뀌어도 켤 때마다 맞춘다(직접 정했으면 그 값을 쓴다)
[ -n "$IP" ] && export MTX_WEBRTCADDITIONALHOSTS="${MTX_WEBRTCADDITIONALHOSTS:-$IP}"

echo "서버 빌드 중..."
cargo build --release --manifest-path server-rs/Cargo.toml
TARGET=$(cargo metadata --no-deps --format-version 1 --manifest-path server-rs/Cargo.toml \
  | sed 's/.*"target_directory":"\([^"]*\)".*/\1/')

# 화면 그림판(투명 그림판 앱). 빌드하지 못해도 강의 서버는 그대로 켠다(버튼만 숨겨진다)
cargo build --release --manifest-path paint-rs/src-tauri/Cargo.toml || echo "그림판 빌드 실패 — 화면 그림판 버튼 없이 실행합니다"
export PAINT_APP="${PAINT_APP:-$TARGET/release/paint-rs}"

export HOST="${HOST:-0.0.0.0}"
nohup "$TARGET/release/lecture-server" >"$RUN/server.log" 2>&1 &
echo $! >"$RUN/server.pid"
sleep 1   # MediaMTX가 인증 요청을 보내므로 서버를 먼저 띄운다
nohup mediamtx server/mediamtx.yml >"$RUN/mediamtx.log" 2>&1 &
echo $! >"$RUN/mediamtx.pid"
sleep 1

for n in server mediamtx; do
  alive "$RUN/$n.pid" && echo "$n 실행 중 (PID $(cat "$RUN/$n.pid"))" \
    || { echo "$n 시작 실패 — 로그: $RUN/$n.log"; tail -5 "$RUN/$n.log"; }
done
echo "접속: http://localhost:${PORT:-8765}  (다른 PC: http://${IP:-<서버IP>}:${PORT:-8765})"
[ "${HTTPS_PORT:-8443}" = 0 ] || echo "HTTPS: https://${IP:-<서버IP>}:${HTTPS_PORT:-8443}  (처음 쓰는 기기는 인증서 설치: docs/manual.md)"
echo "로그: $RUN/server.log, $RUN/mediamtx.log"
