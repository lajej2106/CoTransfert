#!/bin/sh
# ============================================================================
#  Compile CoTransfert et cree cotransfert.jar a la racine du projet
#  (Linux / macOS / WSL). Equivalent Windows : compiler.cmd.
#  Il faut un JDK 21 ou plus recent (javac et jar), pas seulement un Java :
#  cherche dans COTRANSFERT_JDK, JAVA_HOME, le PATH, puis les emplacements usuels.
#  Le jar en place n'est remplace que si toute la compilation a reussi.
# ============================================================================
set -eu
cd "$(dirname -- "$0")/.."

JDK=
essai() { # $1 = dossier bin candidat ; retient le 1er JDK en version >= 21.
    [ -z "$JDK" ] && [ -x "$1/javac" ] && [ -x "$1/jar" ] || return 0
    maj=$("$1/javac" -version 2>&1 | sed -n 's/^javac \([0-9][0-9]*\).*/\1/p')
    [ "${maj:-0}" -ge 21 ] && JDK=$1
    return 0
}

[ -n "${COTRANSFERT_JDK:-}" ] && essai "$COTRANSFERT_JDK/bin"
[ -n "${JAVA_HOME:-}" ] && essai "$JAVA_HOME/bin"
p=$(command -v javac 2>/dev/null || true)
[ -n "$p" ] && essai "$(dirname -- "$p")"
for d in /usr/lib/jvm/* /usr/java/* /opt/java/* "$HOME"/.jdks/* \
         "$HOME"/.sdkman/candidates/java/* \
         /Library/Java/JavaVirtualMachines/*/Contents/Home; do
    essai "$d/bin"
done
if [ -z "$JDK" ]; then
    echo "[ERREUR] Aucun JDK 21 ou plus recent (javac et jar) n'a ete trouve." >&2
    echo "Indiquer son dossier puis relancer : export COTRANSFERT_JDK=/chemin/du/jdk" >&2
    exit 1
fi

echo "Compilation avec $JDK"
rm -rf build/classes
mkdir -p build/classes
"$JDK/javac" --release 21 -encoding UTF-8 -Xlint:all -d build/classes src/main/java/cotransfert/*.java
cp -r src/main/resources/. build/classes/
"$JDK/jar" --create --file build/cotransfert.jar --main-class cotransfert.Agent -C build/classes .
mv -f build/cotransfert.jar cotransfert.jar
echo "OK : $(pwd)/cotransfert.jar"
