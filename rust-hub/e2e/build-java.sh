#!/usr/bin/env bash
# Construit le jar Java (client de reference) et ses classes de test dans $OUT.
# PORT=<n> : client compile pour un autre port de synchronisation (sources copiees,
# depot intact), pour essayer sur un poste ou un vrai hub occupe deja le 47777.
set -euo pipefail
REPO="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="${OUT:-$HOME/cot-java}"
rm -rf "$OUT" && mkdir -p "$OUT/classes" "$OUT/test"
cd "$REPO"
if [ -n "${PORT:-}" ]; then
  mkdir -p "$OUT/depot" && cp -r src "$OUT/depot/" && cd "$OUT/depot"
  sed -i "s/int PORT = 47777;/int PORT = $PORT;/" src/main/java/cotransfert/Transfer.java
  grep -q "int PORT = $PORT;" src/main/java/cotransfert/Transfer.java || { echo "port non remplace"; exit 1; }
fi
javac --release 21 -d "$OUT/classes" $(find src/main/java -name '*.java')
cp -r src/main/resources/. "$OUT/classes/"
jar --create --file "$OUT/cotransfert.jar" --main-class cotransfert.Agent -C "$OUT/classes" .
javac --release 21 -cp "$OUT/classes" -d "$OUT/test" $(find src/test/java -name '*.java')
echo "jar: $OUT/cotransfert.jar"
