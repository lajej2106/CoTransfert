#!/usr/bin/env bash
# Construit le jar Java (client de reference) et ses classes de test dans $OUT.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$HOME/cot-java}"
rm -rf "$OUT" && mkdir -p "$OUT/classes" "$OUT/test"
cd "$REPO"
javac --release 21 -d "$OUT/classes" $(find src/main/java -name '*.java')
cp -r src/main/resources/. "$OUT/classes/"
jar --create --file "$OUT/cotransfert.jar" --main-class cotransfert.Agent -C "$OUT/classes" .
javac --release 21 -cp "$OUT/classes" -d "$OUT/test" $(find src/test/java -name '*.java')
echo "jar: $OUT/cotransfert.jar"
