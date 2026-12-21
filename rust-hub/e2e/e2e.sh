#!/usr/bin/env bash
# Essais de bout en bout : deux clients Java relies par le hub Rust, sur une seule
# machine (Linux / WSL). Rien n'appelle un service reel.
#
#   e2e/build-java.sh && e2e/e2e.sh [clair|secret|absent|conflit|ancien|km|tout]
#
# Si un vrai hub occupe deja le port 47777 : PORT=<n> pour les DEUX scripts.
# Scenarios en parallele : un PORT, un WEB_PORT, un OUT et un WORK pour chacun.
# ancien : OLD_OUT=<dossier de build-java.sh> d'une version anterieure du client.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$HERE/.." && pwd)"
JAVA_OUT="${OUT:-$HOME/cot-java}"
WORK="${WORK:-$(mktemp -d /tmp/cot-e2e.XXXXXX)}"
HUB="${HUB_BIN:-}"
PORT="${PORT:-47777}"
WEB_PORT="${WEB_PORT:-47791}"
T="${T:-30}"                                     # delai max (s) par etape
SECRET=ESSAI-SECRET-PARTAGE
FAILS=0
HUB_PID=; PID1=; PID2=

if [ -z "$HUB" ]; then
  (cd "$CRATE" && cargo build --release -q) || exit 1
  HUB="${CARGO_TARGET_DIR:-$CRATE/target}/release/cotransfert-hub"
fi

ok()   { echo "  OK   $*"; }
ko()   { echo "  ECHEC $*"; FAILS=$((FAILS+1)); }
stop() { [ -n "$1" ] && kill "$1" 2>/dev/null; [ -n "$1" ] && wait "$1" 2>/dev/null; }
cleanup() { stop "$PID1"; stop "$PID2"; stop "$HUB_PID"; HUB_PID=; PID1=; PID2=; }
trap cleanup EXIT

# wait_for <commande...> : vrai des que la commande reussit
wait_for() { for _ in $(seq 1 $((T*4))); do "$@" && return 0; sleep 0.25; done; return 1; }
check() { local what=$1; shift; wait_for "$@" && ok "$what" || ko "$what"; }
has()  { [ -f "$1" ] && grep -q -- "$2" "$1"; }
log_has() { grep -q -- "$2" "$1" 2>/dev/null; }
api() { curl -s -H "Host: 127.0.0.1:$WEB_PORT" "http://127.0.0.1:$WEB_PORT$1"; }
both_have() { has "$WORK/un/A/$1" "$2" && has "$WORK/deux/A/$1" "$2"; }
both_gone() { [ ! -e "$WORK/un/A/$1" ] && [ ! -e "$WORK/deux/A/$1" ]; }
same_trees() { diff -r -x index.tsv -x tmp -x conflicts.log -x resolutions.tsv "$WORK/un/A" "$WORK/deux/A" >/dev/null; }
copies() { find "$WORK/un/A" "$WORK/deux/A" -name "*.conflict-peer-*" | wc -l; }
relie() { api /api/status | grep -q '"state":"active".*"state":"active"'; }
# Le hub ne garde que sa configuration, son journal et la mise a jour scellee du jar.
hub_garde_rien() {
  local n; n=$(find "$WORK/hub" -type f ! -name hub.conf ! -name "cotransfert-hub.*" ! -path "*/cotransfert.maj/*" | wc -l)
  [ "$n" -eq 0 ] && ok "aucun fichier sur le hub" || ko "fichiers sur le hub : $(find "$WORK/hub" -type f | head)"
}

hub_conf() { { echo "role=hub"; echo "root.A=$WORK/hub/ancien-chemin"; echo "root.A2=$WORK/hub/ancien-chemin/"; echo "channel=direct"; printf '%s\n' "$@"; } > "$WORK/hub/hub.conf"; }
start_hub() { "$HUB" --config "$WORK/hub/hub.conf" --port "$PORT" --web-port "$WEB_PORT" --no-supervise >>"$WORK/hub.out" 2>&1 & HUB_PID=$!; sleep 0.5; }
client() { # <un|deux> <nom> [jar]
  { echo "role=client"; echo "conflict=keep-both"; echo "root.$2=$WORK/$1/A"; echo "channel=direct"; [ -n "$KEY" ] && echo "secret=$KEY"; } > "$WORK/$1/cli.conf"
  exec java -Djava.net.preferIPv4Stack=true -jar "${3:-$JAVA_OUT/cotransfert.jar}" --config "$WORK/$1/cli.conf" --no-web --no-browser --peer 127.0.0.1 >>"$WORK/$1.out" 2>&1
}
start1() { client un A "$@" & PID1=$!; }
start2() { client deux A2 "$@" & PID2=$!; }
stop1() { stop "$PID1"; PID1=; }
stop2() { stop "$PID2"; PID2=; }

reset() { # [secret]
  cleanup; KEY="${1:-}"
  rm -rf "$WORK/hub" "$WORK/un" "$WORK/deux" "$WORK"/*.out
  mkdir -p "$WORK/hub" "$WORK/un/A/dir" "$WORK/deux/A"
  echo "du 1" > "$WORK/un/A/un.txt"; echo "profond" > "$WORK/un/A/dir/deep.txt"
  echo "du 2" > "$WORK/deux/A/deux.txt"
  echo "pareil" | tee "$WORK/un/A/commun.txt" > "$WORK/deux/A/commun.txt"
  head -c 9000000 /dev/urandom > "$WORK/un/A/gros.bin"
  if [ -n "$KEY" ]; then hub_conf "secret=$KEY"; else hub_conf; fi
}

echanges() {
  check "fichier du client 1 recu par le client 2" both_have un.txt "du 1"
  check "fichier du client 2 recu par le client 1" both_have deux.txt "du 2"
  check "arbres identiques (dont un fichier de 9 Mo)" same_trees
  check "les deux clients relies (API)" relie
  sleep 2                                        # surveillance live des deux cotes
  echo "tour 1" > "$WORK/un/A/tour.txt";   check "creation live 1 -> 2" both_have tour.txt "tour 1"
  echo "tour 2" > "$WORK/deux/A/tour.txt"; check "modification live 2 -> 1" both_have tour.txt "tour 2"
  echo "tour 1" > "$WORK/un/A/tour.txt";   check "retour au contenu precedent" both_have tour.txt "tour 1"
  rm "$WORK/deux/A/tour.txt";              check "suppression live 2 -> 1" both_gone tour.txt
  rm -r "$WORK/un/A/dir";                  check "dossier supprime 1 -> 2" both_gone dir/deep.txt
  echo "modifie" > "$WORK/deux/A/commun.txt"; check "fichier identique au depart, modifie" both_have commun.txt "modifie"
  for i in $(seq 1 100); do echo "un $i" > "$WORK/un/A/r1-$i.txt"; echo "deux $i" > "$WORK/deux/A/r2-$i.txt"; done
  check "rafales croisees (200 fichiers)" same_trees
  [ "$(ls "$WORK/deux/A" | grep -c '^r[12]-')" -eq 200 ] && ok "rafales completes" || ko "rafales incompletes"
  [ "$(copies)" -eq 0 ] && ok "aucun faux conflit" || ko "faux conflit"
  hub_garde_rien
}

run_clair() { echo "== deux clients, en clair"; reset; start_hub; start1; start2; echanges; }

run_secret() {
  echo "== deux clients, sessions chiffrees"
  reset "$SECRET"; start_hub; start1; start2; echanges
  log_has "$WORK/hub.out" "sessions chiffrees" && ok "hub en sessions chiffrees" || ko "pas de chiffrement"
  grep -qE "un\.txt|tour\.txt|$SECRET" "$WORK/hub/cotransfert-hub.log" && ko "noms de fichiers ou secret dans le journal" || ok "ni nom de fichier ni secret dans le journal"
  stop2; KEY=UN-AUTRE-SECRET-ASSEZ-LONG; echo "intrus" > "$WORK/deux/A/intrus.txt"; start2
  check "mauvais secret refuse" log_has "$WORK/hub.out" "refusee"
  [ ! -e "$WORK/un/A/intrus.txt" ] && ok "mauvais secret : rien n'est passe" || ko "mauvais secret accepte"
}

run_absent() {
  echo "== un client absent : l'autre attend, rien n'est perdu"
  reset; start_hub; start1; start2
  check "synchro initiale" same_trees; sleep 17     # index enregistre toutes les 15 s
  stop2
  check "client 1 en attente" log_has "$WORK/hub.out" "en attente de A2"
  echo "sans le 2" > "$WORK/un/A/un.txt"; rm -r "$WORK/un/A/dir"; echo "nouveau" > "$WORK/un/A/neuf.txt"
  echo "hors ligne" > "$WORK/deux/A/deux.txt"
  # le client 1 redemarre plusieurs fois, toujours seul : sa suppression ne doit pas etre oubliee
  for _ in 1 2; do stop1; start1; sleep 3; done
  local n; n=$(grep -c "scan initial" "$WORK/un/cotransfert.log")
  sleep 3; [ "$n" -ge 1 ] && [ "$(grep -c "scan initial" "$WORK/un/cotransfert.log")" -eq "$n" ] && ok "client seul : pas de parcours en boucle" || ko "parcours en boucle"
  start2
  check "modification rattrapee" both_have un.txt "sans le 2"
  check "creation rattrapee" both_have neuf.txt "nouveau"
  check "modification du client 2 rattrapee" both_have deux.txt "hors ligne"
  check "suppression rattrapee, pas de retour du fichier" both_gone dir/deep.txt
  stop "$HUB_PID"; start_hub                       # hub redemarre : aucun etat a retrouver
  check "relies apres redemarrage du hub" relie
  sleep 4; echo "apres" > "$WORK/deux/A/apres.txt"; check "live apres redemarrage du hub" both_have apres.txt "apres"
  check "arbres identiques" same_trees
  [ "$(copies)" -eq 0 ] && ok "aucun faux conflit" || ko "faux conflit"
  hub_garde_rien
}

run_conflit() {
  echo "== meme fichier modifie des deux cotes sans lien : vrai conflit, sur un client"
  reset; start_hub; start1; start2
  check "synchro initiale" same_trees; sleep 17
  stop1; stop2
  echo "version 1" > "$WORK/un/A/commun.txt"; sleep 1.2; echo "version 2" > "$WORK/deux/A/commun.txt"
  mkdir -p "$WORK/un/A/.cotransfert" "$WORK/deux/A/.cotransfert"
  echo "*.log1" > "$WORK/un/A/.cotransfert/.syncignore"; sleep 1.2; echo "*.log2" > "$WORK/deux/A/.cotransfert/.syncignore"
  start1; start2
  une_copie() { [ "$(copies)" -eq 1 ]; }
  check "une copie de conflit" une_copie
  has "$WORK/un/A/commun.txt" "version 1" && ok "version du client 1 intacte" || ko "client 1 ecrase"
  has "$WORK/deux/A/commun.txt" "version 2" && ok "version du client 2 intacte" || ko "client 2 ecrase"
  regles() { cmp -s "$WORK/un/A/.cotransfert/.syncignore" "$WORK/deux/A/.cotransfert/.syncignore"; }
  check ".syncignore : le meme des deux cotes" regles
  log_has "$WORK/un/cotransfert.log" "maitre=true" && ! log_has "$WORK/deux/cotransfert.log" "maitre=true" && ok "un seul maitre, designe par le hub" || ko "maitre"
  hub_garde_rien
}

run_ancien() {
  echo "== client ancien (sans le cadre pret) avec un client actuel"
  local old="${OLD_OUT:-}/cotransfert.jar"
  [ -f "$old" ] || { echo "  IGNORE (OLD_OUT non indique)"; return; }
  reset; start_hub; start1 "$old"; sleep 4; start2; echanges
}

run_km() {
  echo "== clavier-souris entre deux clients, relaye par le hub (doublures : ni ecran ni souris reels)"
  local cp="$JAVA_OUT/classes:$JAVA_OUT/test:$JAVA_OUT/e2e"
  reset "$SECRET"; hub_conf "secret=$SECRET" "km.enabled=true"; start_hub "$WORK/hub.conf"
  km_actif() { api /api/status | grep -q '"km":{"enabled":true'; }
  check "API : relais actif" km_actif
  java -cp "$cp" cotransfert.KmRelayMain "$PORT" "$SECRET" actif | tee "$WORK/km.out" | grep -E "^  (OK|ECHEC)"
  [ "${PIPESTATUS[0]}" -eq 0 ] || ko "relais clavier-souris"
  grep -qE "copie de|key 65" "$WORK/hub.out" && ko "frappes ou texte dans le journal" || ok "ni frappe ni texte dans le journal du hub"
  reset "$SECRET"; hub_conf "secret=$SECRET"; start_hub "$WORK/hub.conf"
  java -cp "$cp" cotransfert.KmRelayMain "$PORT" "$SECRET" inactif | grep -E "^  (OK|ECHEC)"
  [ "${PIPESTATUS[0]}" -eq 0 ] || ko "relais inactif par defaut"
}

mkdir -p "$JAVA_OUT/e2e"
javac --release 21 -cp "$JAVA_OUT/classes:$JAVA_OUT/test" -d "$JAVA_OUT/e2e" "$HERE/KmRelayMain.java" || exit 1
case "${1:-tout}" in
  clair|secret|absent|conflit|ancien|km) "run_$1" ;;
  tout) run_clair; run_secret; run_absent; run_conflit; run_ancien; run_km ;;
  *) echo "scenario inconnu : $1"; exit 2 ;;
esac
cleanup
echo "== journaux dans $WORK"
[ "$FAILS" -eq 0 ] && { echo "TOUT EST VERT"; exit 0; } || { echo "$FAILS ECHEC(S)"; exit 1; }
