#!/usr/bin/env bash
# 강의도구 앱의 새 버전을 낸다: 버전 번호 변경 → 커밋 → 태그 → 푸시. 설치 파일은 GitHub가 만들어 공개한다.
# 사용법: CHANGELOG.md에 새 버전 내용을 적은 뒤  scripts/release.sh 0.2.0
set -euo pipefail
cd "$(dirname "$0")/.."
V="${1:-}"; TOML=app-rs/src-tauri/Cargo.toml; LOCK=app-rs/src-tauri/Cargo.lock
die() { echo "$1" >&2; exit 1; }
[[ "$V" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "사용법: scripts/release.sh 0.2.0"
[ "$(git branch --show-current)" = main ] || die "main 브랜치에서 실행하세요."
[ -z "$(git status --porcelain -- . ':!CHANGELOG.md')" ] || die "커밋하지 않은 변경이 있습니다. 먼저 커밋하세요. (CHANGELOG.md는 괜찮습니다)"
! git rev-parse -q --verify "refs/tags/v$V" >/dev/null || die "v$V 은(는) 이미 있습니다."
[ -n "$(scripts/changelog.sh "$V")" ] || die "CHANGELOG.md에 '## [$V] - 날짜'와 바뀐 내용을 먼저 적어 주세요."
REMOTE=$(git config branch.main.remote || true); [ -n "$REMOTE" ] || die "main이 올라갈 저장소가 정해져 있지 않습니다."

echo "강의도구 앱 v$V"; scripts/changelog.sh "$V"; echo
read -r -p "$(git remote get-url "$REMOTE") 에 올려 누구나 받을 수 있게 공개합니다. 계속할까요? [y/N] " ok
[[ "$ok" == [yY] ]] || die "그만둡니다."

# 버전 번호는 Cargo.toml 한 곳에만 있고, Cargo.lock은 거기에 맞춘다
perl -0pi -e "s/^version = \"[^\"]*\"/version = \"$V\"/m" "$TOML"
perl -0pi -e "s/(name = \"lecture-app\"\nversion = )\"[^\"]*\"/\$1\"$V\"/" "$LOCK"
git add "$TOML" "$LOCK" CHANGELOG.md
git diff --cached --quiet || git commit -qm "강의도구 앱 v$V"
git tag -a "v$V" -m "강의도구 앱 v$V"
git push --atomic "$REMOTE" main "v$V"
echo "올렸습니다. 설치 파일이 다 만들어지면 다운로드 페이지에 나타납니다."
