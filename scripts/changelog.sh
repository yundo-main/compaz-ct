#!/usr/bin/env bash
# CHANGELOG.md에서 한 버전의 내용만 뽑는다. 예: scripts/changelog.sh 0.1.0
awk -v v="## [$1]" 'index($0, "## [") == 1 { on = index($0, v) == 1; next } on' "$(dirname "$0")/../CHANGELOG.md" | sed -e '/./,$!d'
