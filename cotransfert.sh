#!/bin/sh
# ============================================================================
#  CoTransfert - point d'entree unique (Linux / macOS / WSL).
#  Equivalent POSIX de CoTransfert.cmd :
#   - trouve tout seul un Java 21 ou plus recent deja present sur le poste ;
#   - lance l'agent DETACHE (aucun terminal tenu ouvert), puis rend la main ;
#     le journal va dans cotransfert.log, a cote de cotransfert.conf ;
#   - l'agent ouvre/affiche la page de CoTransfert : tout le reglage (role,
#     dossiers, canaux) se fait dans cette page (http://localhost:47790/).
#  Rien n'est installe, aucun droit root n'est demande.
#  Le redemarrage et la mise a jour du jar sont faits en Java (Relance,
#  Updater) ; ce script ne fait qu'un filet de securite sur le jar au demarrage.
#
#  ./cotransfert.sh --console       garde ce terminal (diagnostic) : messages a
#                                   l'ecran, Ctrl-C arrete CoTransfert.
#  ./cotransfert.sh --trouver-java  affiche le java retenu et s'arrete.
# ============================================================================
set -u

SELF=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cd "$SELF" || exit 1
JAR="$SELF/cotransfert.jar"

# --- Options du script. Les modes ponctuels (secret, valise, mesure de debit)
#     ecrivent a l'ecran : ils gardent le terminal eux aussi. Tous les
#     arguments sont par ailleurs passes tels quels a l'agent.
CONSOLE=
TROUVER=
for a in "$@"; do
    case "$a" in
        --console|--new-secret|--export|--import|--bench|--no-web) CONSOLE=1 ;;
        --trouver-java) TROUVER=1 ;;
    esac
done

# --- Mise a jour recue par le canal de transfert. Fichiers a cote du jar :
#       cotransfert.jar.nouveau    version telechargee et verifiee par l'agent
#       cotransfert.jar.precedent  version remplacee, gardee pour revenir en arriere
#       cotransfert.jar.essai      temoin : la version en place n'a pas encore
#                                  prouve qu'elle demarre (l'agent le retire)
#     Chaque etape copie puis renomme : il reste toujours un cotransfert.jar
#     complet. Si un agent tourne deja, rien ne doit changer ici.
echange() {
    # Jar absent : on prend la version en attente, sinon la precedente.
    [ ! -f "$JAR" ] && [ -f "$JAR.nouveau" ] && mv -f "$JAR.nouveau" "$JAR" 2>/dev/null
    [ ! -f "$JAR" ] && [ -f "$JAR.precedent" ] && cp -f "$JAR.precedent" "$JAR" 2>/dev/null
    # Temoin encore la : la derniere version installee n'a jamais tenu.
    # On remet la precedente.
    if [ -f "$JAR.essai" ] && [ -f "$JAR.precedent" ]; then
        if cp -f "$JAR.precedent" "$JAR.retour" 2>/dev/null && mv -f "$JAR.retour" "$JAR" 2>/dev/null; then
            rm -f "$JAR.essai" 2>/dev/null
        fi
    fi
    [ -f "$JAR.retour" ] && rm -f "$JAR.retour" 2>/dev/null
    # Version en attente : l'ancienne est gardee, la nouvelle prend sa place.
    [ ! -f "$JAR.nouveau" ] && return 0
    [ -f "$JAR.essai" ] && return 0
    cp -f "$JAR" "$JAR.precedent" 2>/dev/null || return 0
    echo essai > "$JAR.essai"
    mv -f "$JAR.nouveau" "$JAR" 2>/dev/null || rm -f "$JAR.essai" 2>/dev/null
    return 0
}

echange

if [ ! -f "$JAR" ]; then
    echo "[ERREUR] cotransfert.jar est introuvable a cote de ce script :"
    echo "         $SELF"
    exit 1
fi

# --- Recherche de Java : choix force, JAVA_HOME, PATH, puis emplacements usuels.
JAVA=

essai() { # $1 = chemin d'un java candidat ; retient le 1er en version >= 21.
    [ -n "$JAVA" ] && return 0
    [ -z "${1:-}" ] && return 0
    [ -x "$1" ] || return 0
    ver=$("$1" -version 2>&1 | head -n 1)
    v=$(printf '%s\n' "$ver" | sed -n 's/.*version "\([^"]*\)".*/\1/p')
    [ -z "$v" ] && return 0
    maj=${v%%.*}; maj=${maj%%-*}; maj=${maj%%+*}; maj=${maj%%_*}
    case "$maj" in ''|*[!0-9]*) return 0 ;; esac
    [ "$maj" -ge 21 ] 2>/dev/null && JAVA="$1"
    return 0
}

dossier() { # $1 = emplacement d'installation ; essaie chaque sous-dossier.
    [ -n "$JAVA" ] && return 0
    [ -d "$1" ] || return 0
    for d in "$1"/*; do
        [ -d "$d" ] || continue
        essai "$d/bin/java"
        essai "$d/Contents/Home/bin/java"
        essai "$d/jre/bin/java"
    done
    return 0
}

[ -n "${COTRANSFERT_JAVA:-}" ] && essai "$COTRANSFERT_JAVA"
[ -z "$JAVA" ] && [ -n "${JAVA_HOME:-}" ] && essai "$JAVA_HOME/bin/java"
if [ -z "$JAVA" ]; then p=$(command -v java 2>/dev/null); [ -n "$p" ] && essai "$p"; fi
dossier "/usr/lib/jvm"
dossier "/usr/java"
dossier "/opt/java"
dossier "/opt"
dossier "$HOME/.jdks"
dossier "$HOME/.sdkman/candidates/java"
dossier "$HOME/.jabba/jdk"
dossier "$HOME/.jenv/versions"
dossier "/Library/Java/JavaVirtualMachines"
dossier "$HOME/Library/Java/JavaVirtualMachines"
dossier "/usr/local/opt"
dossier "/opt/homebrew/opt"
dossier "$HOME/.local/share/JetBrains/Toolbox/apps"

if [ -z "$JAVA" ]; then
    echo "[ERREUR] Aucun Java 21 ou plus recent n'a ete trouve sur ce poste."
    echo
    echo "CoTransfert n'installe rien : il utilise un Java deja present."
    echo "Si un Java 21+ existe ailleurs, indique son emplacement puis relance :"
    echo "    export COTRANSFERT_JAVA=/chemin/vers/bin/java"
    echo
    exit 1
fi

if [ -n "$TROUVER" ]; then
    echo "$JAVA"
    exit 0
fi

PAGE="http://localhost:47790/"

# --- Lancement normal : detache, sans terminal. L'agent gere lui-meme son
#     journal (cotransfert.log) et son redemarrage (Relance, cote Java).
if [ -z "$CONSOLE" ]; then
    if command -v setsid >/dev/null 2>&1; then
        setsid "$JAVA" -Djava.net.preferIPv4Stack=true -jar "$JAR" "$@" </dev/null >/dev/null 2>&1 &
    else
        nohup "$JAVA" -Djava.net.preferIPv4Stack=true -jar "$JAR" "$@" </dev/null >/dev/null 2>&1 &
    fi
    echo "CoTransfert demarre avec $JAVA"
    echo "Page de reglage : $PAGE   (journal : $SELF/cotransfert.log)"
    exit 0
fi

# --- Mode console (diagnostic) : l'agent reste au premier plan. Code de sortie
#     75 : il demande a etre relance (reglages modifies, changement de canal,
#     mise a jour) ; COTRANSFERT_RELANCE=1 lui dit de ne pas rouvrir la page,
#     deja ouverte, qui se reconnecte toute seule.
export COTRANSFERT_CONSOLE=1
echo "CoTransfert demarre avec $JAVA"
echo "Page : $PAGE . Ctrl-C ferme CoTransfert."
echo
CODE=0
while :; do
    "$JAVA" -Djava.net.preferIPv4Stack=true -jar "$JAR" "$@"
    CODE=$?
    export COTRANSFERT_RELANCE=1
    if [ "$CODE" = 75 ]; then
        echange
        continue
    fi
    break
done
if [ "$CODE" != 0 ]; then
    echo
    echo "CoTransfert s'est arrete avec le code $CODE."
fi
exit "$CODE"
