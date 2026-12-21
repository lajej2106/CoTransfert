#!/usr/bin/env bash
# Essais de bout en bout : hub Rust <-> client Java de reference, sur une seule
# machine (Linux / WSL). Canaux : direct (clair puis chiffre), disque, drime
# (faux serveur Drime des tests Java). Rien n'appelle un service reel.
#
#   e2e/build-java.sh && e2e/e2e.sh [direct|secret|disque|drime|...|tout]
#
# Si un vrai hub occupe deja le port 47777 : PORT=<n> pour les DEUX scripts.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$HERE/.." && pwd)"
JAVA_OUT="${OUT:-$HOME/cot-java}"
JAR="$JAVA_OUT/cotransfert.jar"
WORK="${WORK:-$(mktemp -d /tmp/cot-e2e.XXXXXX)}"
HUB="${HUB_BIN:-}"
PORT="${PORT:-47777}"
WEB_PORT="${WEB_PORT:-47791}"
FAILS=0
PIDS=()

if [ -z "$HUB" ]; then
  (cd "$CRATE" && cargo build --release -q) || exit 1
  HUB="${CARGO_TARGET_DIR:-$CRATE/target}/release/cotransfert-hub"
fi

ok()   { echo "  OK   $*"; }
ko()   { echo "  ECHEC $*"; FAILS=$((FAILS+1)); }
cleanup() { for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done; wait 2>/dev/null; PIDS=(); }
trap cleanup EXIT

# wait_for <secondes> <commande...> : vrai des que la commande reussit
wait_for() { local t=$1; shift; for _ in $(seq 1 $((t*4))); do "$@" && return 0; sleep 0.25; done; return 1; }
same() { [ -f "$1" ] && [ -f "$2" ] && cmp -s "$1" "$2"; }
gone() { [ ! -e "$1" ]; }
has()  { [ -f "$1" ] && grep -q -- "$2" "$1"; }
copies() { find "$1" -name "*.conflict-peer-*" -not -path "*/.cotransfert/*" | wc -l; }
copies_is() { [ "$(copies "$1")" -eq "$2" ]; }
copy_has() { grep -rqs --include="*.conflict-peer-*" -- "$2" "$1"; }
api() { curl -s -H "Host: 127.0.0.1:$WEB_PORT" "http://127.0.0.1:$WEB_PORT$1"; }
api_post() { curl -s -H 'Content-Type: application/json' -H 'X-CoTransfert: 1' -d "$2" "http://127.0.0.1:$WEB_PORT$1"; }

start_hub() { # <conf>
  "$HUB" --config "$1" --port "$PORT" --web-port $WEB_PORT --no-supervise >"$WORK/hub.out" 2>&1 & PIDS+=($!)
  sleep 0.5
}
start_client() { # <conf> [args...]
  local conf=$1; shift
  java -Djava.net.preferIPv4Stack=true -jar "$JAR" --config "$conf" --no-web --no-browser "$@" >"$WORK/client.out" 2>&1 & PIDS+=($!)
}

reset() {
  cleanup
  rm -rf "$WORK/hub" "$WORK/cli" "$WORK/relais" "$WORK"/*.conf "$WORK"/*.log
  mkdir -p "$WORK/hub/A/dir" "$WORK/hub/B" "$WORK/cli/A" "$WORK/cli/B" "$WORK/relais"
  echo "hub-a" > "$WORK/hub/A/a.txt"
  echo "profond" > "$WORK/hub/A/dir/deep.txt"
  echo "pareil" > "$WORK/hub/A/common.txt"
  echo "b du hub" > "$WORK/hub/B/b.txt"
  echo "cli-c" > "$WORK/cli/A/c.txt"
  echo "pareil" > "$WORK/cli/A/common.txt"
  echo "pareil" > "$WORK/hub/A/common2.txt"; echo "pareil" > "$WORK/cli/A/common2.txt"
  head -c 3000000 /dev/urandom > "$WORK/cli/A/gros.bin"
}

hub_conf() { # <canal> [lignes...]
  local ch=$1; shift
  { echo "role=hub"; echo "conflict=keep-both"; echo "root.A=$WORK/hub/A"; echo "root.B=$WORK/hub/B"; echo "channel=$ch";
    for l in "$@"; do echo "$l"; done; } > "$WORK/hub.conf"
}
cli_conf() { # <canal> [lignes...]
  local ch=$1; shift
  { echo "role=client"; echo "conflict=keep-both"; echo "root.A=$WORK/cli/A"; echo "root.B=$WORK/cli/B"; echo "channel=$ch";
    for l in "$@"; do echo "$l"; done; } > "$WORK/cli.conf"
}

# Scenario commun, quel que soit le canal. $1 = delai max (s) par etape.
scenario() {
  local T=$1
  wait_for "$T" same "$WORK/hub/A/a.txt" "$WORK/cli/A/a.txt" && ok "fichier du hub recu par le client" || ko "a.txt hub -> client"
  wait_for "$T" same "$WORK/hub/A/dir/deep.txt" "$WORK/cli/A/dir/deep.txt" && ok "sous-dossier" || ko "dir/deep.txt"
  wait_for "$T" same "$WORK/cli/A/c.txt" "$WORK/hub/A/c.txt" && ok "fichier du client recu par le hub" || ko "c.txt client -> hub"
  wait_for "$T" same "$WORK/cli/A/gros.bin" "$WORK/hub/A/gros.bin" && ok "gros fichier (3 Mo)" || ko "gros.bin"
  wait_for "$T" same "$WORK/hub/B/b.txt" "$WORK/cli/B/b.txt" && ok "deuxieme dossier" || ko "B/b.txt"
  { gone "$WORK/hub/B/a.txt" && gone "$WORK/hub/A/b.txt" && gone "$WORK/cli/B/c.txt"; } && ok "dossiers isoles (pas de melange A/B)" || ko "melange de dossiers"

  echo "live hub" > "$WORK/hub/A/live-hub.txt"
  wait_for "$T" same "$WORK/hub/A/live-hub.txt" "$WORK/cli/A/live-hub.txt" && ok "creation live sur le hub" || ko "live hub -> client"
  echo "cli-c v2" > "$WORK/cli/A/c.txt"
  wait_for "$T" has "$WORK/hub/A/c.txt" "v2" && ok "modification live sur le client" || ko "modif client -> hub"
  rm "$WORK/hub/A/a.txt"
  wait_for "$T" gone "$WORK/cli/A/a.txt" && ok "suppression live sur le hub" || ko "suppression hub -> client"
  rm "$WORK/cli/A/dir/deep.txt"
  wait_for "$T" gone "$WORK/hub/A/dir/deep.txt" && ok "suppression live sur le client" || ko "suppression client -> hub"
  # fichiers deja identiques avant la premiere synchro : jamais transferes, mais en phase
  echo "pareil, modifie sur le client" > "$WORK/cli/A/common.txt"
  wait_for "$T" has "$WORK/hub/A/common.txt" "modifie" && ok "fichier identique au depart, modifie sur le client" || ko "common.txt client -> hub"
  echo "pareil, modifie sur le hub" > "$WORK/hub/A/common2.txt"
  wait_for "$T" has "$WORK/cli/A/common2.txt" "modifie" && ok "fichier identique au depart, modifie sur le hub" || ko "common2.txt hub -> client"
  { copies_is "$WORK/hub/A" 0 && copies_is "$WORK/cli/A" 0; } && ok "aucun faux conflit" || ko "faux conflit"
}

# Conflit (sessions coupees), resolution par l'API du hub, propagation du choix
conflict_scenario() { # <canal> <delai> [args client...]
  local T=$2; shift 2
  kill "${PIDS[-1]}" 2>/dev/null; wait "${PIDS[-1]}" 2>/dev/null; unset 'PIDS[-1]'
  sleep 1
  echo "version hub" > "$WORK/hub/A/common.txt"
  sleep 1.2                                # le client est le plus recent : la copie de conflit va au hub
  echo "version client" > "$WORK/cli/A/common.txt"
  rm "$WORK/hub/A/live-hub.txt"            # suppression hors session (hub)
  start_client "$WORK/cli.conf" "$@"
  wait_for "$T" copies_is "$WORK/hub/A" 1 && ok "conflit garde des deux cotes (keep-both) sur le hub" || ko "copie de conflit hub"
  has "$WORK/hub/A/common.txt" "version hub" && ok "version locale du hub intacte" || ko "common.txt hub ecrase"
  wait_for "$T" gone "$WORK/cli/A/live-hub.txt" && ok "suppression hors session propagee" || ko "suppression hors session"
  local n; n=$(api /api/conflicts | grep -o '"count":[0-9]*' | cut -d: -f2)
  [ "${n:-0}" = "1" ] && ok "API /api/conflicts : 1 conflit" || ko "API conflits ($n)"
  # le client continue d'ecrire : la copie suit sa derniere version, sans s'accumuler
  for i in 2 3; do
    echo "version client $i" > "$WORK/cli/A/common.txt"
    wait_for "$T" copy_has "$WORK/hub/A" "version client $i" || ko "version client $i non gardee"
  done
  sleep 1
  copies_is "$WORK/hub/A" 1 && ok "une seule copie, la derniere version du client" || ko "copies accumulees"
  local r; r=$(api_post /api/conflicts/resolve '{"all":true,"root":"A","keep":"mine"}')
  echo "$r" | grep -q '"ok":true' && ok "resolution par l'API" || ko "resolution API : $r"
  copies_is "$WORK/hub/A" 0 && ok "copie retiree sur le hub" || ko "copie hub restante"
  wait_for "$T" has "$WORK/cli/A/common.txt" "version hub" && ok "choix applique sur le client" || ko "choix non applique client"
  wait_for "$T" copies_is "$WORK/cli/A" 0 && ok "copie du client retiree (choix explicite acquitte)" || ko "copie client restante"
}

run_direct() {
  echo "== direct (en clair, boucle locale)"
  reset; hub_conf direct; cli_conf direct
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1
  scenario 20
  api /api/status | grep -q '"connected":true' && ok "API /api/status : pair connecte" || ko "status pair"
  conflict_scenario direct 30 --peer 127.0.0.1
}

run_secret() {
  echo "== direct chiffre (secret partage)"
  reset; hub_conf direct "secret=ESSAI-SECRET-PARTAGE"; cli_conf direct "secret=ESSAI-SECRET-PARTAGE"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1
  scenario 30
  grep -q "sessions chiffrees" "$WORK/hub.out" && ok "hub en sessions chiffrees" || ko "pas de chiffrement"
  cleanup
  echo "-- mauvais secret : refuse, rien n'est ecrit"
  echo "intrus" > "$WORK/cli/A/intrus.txt"
  cli_conf direct "secret=UN-AUTRE-SECRET-ASSEZ-LONG"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1
  sleep 6
  gone "$WORK/hub/A/intrus.txt" && ok "mauvais secret : aucune ecriture" || ko "mauvais secret accepte"
  wait_for 10 grep -q "secret partage incorrect\|refusee" "$WORK/hub.out" && ok "refus journalise" || ko "refus non journalise"
}

run_disque() {
  echo "== disque (lots chiffres dans un dossier relais)"
  reset
  hub_conf disque "relay=$WORK/relais" "secret=ESSAI-LOTS-PARTAGES-01"; cli_conf disque "relay=$WORK/relais" "secret=ESSAI-LOTS-PARTAGES-01"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf"
  scenario 60
  ls "$WORK/relais/A" >/dev/null 2>&1 && ok "lots deposes dans le relais" || ko "relais vide"
  conflict_scenario disque 90
}

run_drime() {
  echo "== drime (faux serveur Drime, API REST)"
  reset
  java -cp "$JAVA_OUT/classes:$JAVA_OUT/test:$JAVA_OUT/e2e" cotransfert.FakeDrimeMain jeton-essai >"$WORK/drime.out" 2>&1 & PIDS+=($!)
  wait_for 10 grep -q http "$WORK/drime.out" || { ko "faux serveur Drime"; return; }
  local url; url=$(head -1 "$WORK/drime.out")
  hub_conf drime "drime.token=jeton-essai" "drime.url=$url" "secret=ESSAI-DRIME-PARTAGE-01"
  cli_conf drime "drime.token=jeton-essai" "drime.url=$url" "secret=ESSAI-DRIME-PARTAGE-01"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf"
  scenario 90
  grep -q "jeton-essai" "$WORK/hub.out" "$WORK/hub/cotransfert-hub.log" 2>/dev/null && ko "jeton dans le journal" || ok "jeton absent du journal"
}

run_syncignore() {
  echo "== .syncignore synchronise (regles ecrites sur le client, modele sur le hub)"
  reset; hub_conf direct; cli_conf direct
  mkdir -p "$WORK/cli/A/.cotransfert"
  printf '# regles du client\n*.log\n**/build\n' > "$WORK/cli/A/.cotransfert/.syncignore"
  echo "journal" > "$WORK/hub/A/trace.log"
  mkdir -p "$WORK/hub/A/build" && echo "objet" > "$WORK/hub/A/build/x.o"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1
  wait_for 20 same "$WORK/cli/A/.cotransfert/.syncignore" "$WORK/hub/A/.cotransfert/.syncignore" \
    && ok "regles du client adoptees par le hub (le modele ne l'emporte pas)" || ko ".syncignore non adopte"
  wait_for 20 same "$WORK/hub/A/common.txt" "$WORK/cli/A/common.txt"
  sleep 3
  cleanup; start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1   # regles relues au demarrage
  echo "apres" > "$WORK/hub/A/apres.txt"; echo "x" > "$WORK/hub/A/encore.log"
  wait_for 20 same "$WORK/hub/A/apres.txt" "$WORK/cli/A/apres.txt" && ok "synchro normale apres les regles" || ko "apres.txt"
  { gone "$WORK/cli/A/encore.log" && gone "$WORK/cli/A/build/x.o"; } && ok "fichiers exclus non envoyes" || ko "fichiers exclus envoyes"
}

run_migration() {
  echo "== migration : hub Java remplace par le hub Rust sur les memes dossiers"
  reset; hub_conf direct; cli_conf direct
  java -Djava.net.preferIPv4Stack=true -jar "$JAR" --config "$WORK/hub.conf" --no-web --no-browser >"$WORK/javahub.out" 2>&1 & PIDS+=($!)
  sleep 2; start_client "$WORK/cli.conf" --peer 127.0.0.1
  wait_for 30 same "$WORK/cli/A/c.txt" "$WORK/hub/A/c.txt" && wait_for 30 same "$WORK/hub/A/a.txt" "$WORK/cli/A/a.txt" \
    && ok "synchro initiale par le hub Java" || ko "hub Java"
  sleep 3; cleanup
  echo "modifie hors ligne" > "$WORK/hub/A/a.txt"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" --peer 127.0.0.1
  wait_for 30 has "$WORK/cli/A/a.txt" "hors ligne" && ok "modification hors ligne reprise par le hub Rust" || ko "reprise hub Rust"
  echo "live" > "$WORK/cli/A/live.txt"
  wait_for 20 same "$WORK/cli/A/live.txt" "$WORK/hub/A/live.txt" && ok "live apres migration" || ko "live apres migration"
  { copies_is "$WORK/hub/A" 0 && copies_is "$WORK/cli/A" 0; } && ok "aucun faux conflit apres migration" || ko "faux conflit apres migration"
  local resent; resent=$(grep -o "reconciliation: [0-9]* pousse" "$WORK/hub.out" | awk '{s+=$2} END{print s+0}')
  [ "$resent" -le 1 ] && ok "rien n'est renvoye inutilement ($resent envoi)" || ko "renvois inutiles : $resent"
}

# Deux clients sur le meme dossier du hub : un nom par client (A et A2), un seul
# chemin sur le hub. Le hub relaie tout d'un client a l'autre.
start_client2() { # [args...]
  java -Djava.net.preferIPv4Stack=true -jar "$JAR" --config "$WORK/poste2/cli.conf" --no-web --no-browser "$@" >"$WORK/client2.out" 2>&1 & PID2=$!; PIDS+=($PID2)
}
stop_client2() { kill "$PID2" 2>/dev/null; wait "$PID2" 2>/dev/null; sleep 1; }
all_have() { has "$WORK/hub/A/$1" "$2" && has "$WORK/cli/A/$1" "$2" && has "$WORK/poste2/A/$1" "$2"; }
all_gone() { gone "$WORK/hub/A/$1" && gone "$WORK/cli/A/$1" && gone "$WORK/poste2/A/$1"; }
no_copies() { copies_is "$WORK/hub/A" 0 && copies_is "$WORK/cli/A" 0 && copies_is "$WORK/poste2/A" 0; }
same_trees() { diff -r -x .cotransfert "$WORK/hub/A" "$WORK/cli/A" >/dev/null && diff -r -x .cotransfert "$WORK/hub/A" "$WORK/poste2/A" >/dev/null; }

# Systeme qui refuse la surveillance (limite inotify) : le hub parcourt le dossier.
run_sans_surveillance() {
  echo "== deux clients, limite inotify atteinte sur le hub"
  local real="$HUB"
  # inotify_add_watch remplace : refuse comme le noyau au-dela de 2 dossiers
  cat > "$WORK/limite.c" <<'FIN'
#include <errno.h>
#include <stdint.h>
int inotify_add_watch(int fd, const char *path, uint32_t mask) {
  static int n;
  (void)fd; (void)path; (void)mask;
  if (n >= 2) { errno = ENOSPC; return -1; }
  return ++n;
}
FIN
  if ! cc -shared -fPIC -o "$WORK/limite.so" "$WORK/limite.c" 2>/dev/null; then
    echo "  IGNORE (pas de compilateur C)"; return
  fi
  printf '#!/bin/sh\nLD_PRELOAD="%s" exec "%s" "$@"\n' "$WORK/limite.so" "$real" > "$WORK/hub-limite.sh"
  chmod +x "$WORK/hub-limite.sh"
  HUB="$WORK/hub-limite.sh"
  run_deux direct 60 --peer 127.0.0.1
  grep -q "dossier parcouru regulierement" "$WORK/hub.out" && ok "hub sans surveillance du systeme" || ko "limite inotify non atteinte"
  HUB="$real"
}

run_deux() { # <canal> <delai> [args client...]
  local ch=$1 T=$2; shift 2
  echo "== deux clients sur un dossier du hub ($ch)"
  reset; rm -rf "$WORK/poste2"; mkdir -p "$WORK/poste2/A"
  local extra=(); [ "$ch" = disque ] && extra=("relay=$WORK/relais" "secret=ESSAI-LOTS-PARTAGES-01")
  hub_conf "$ch" "${extra[@]}"; cli_conf "$ch" "${extra[@]}"
  # client 1 seul d'abord : son index existe avant l'arrivee du client 2
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" "$@"
  wait_for "$T" same "$WORK/cli/A/gros.bin" "$WORK/hub/A/gros.bin" && wait_for "$T" same "$WORK/hub/A/a.txt" "$WORK/cli/A/a.txt" \
    && ok "client 1 seul" || ko "client 1 seul"
  sleep 17; cleanup                             # l'index est enregistre toutes les 15 s
  # client 2 ajoute, AVANT l'autre dans le fichier (l'ordre ne doit rien changer)
  { echo "root.A2=$WORK/hub/A"; cat "$WORK/hub.conf"; } > "$WORK/hub.conf.tmp" && mv "$WORK/hub.conf.tmp" "$WORK/hub.conf"
  { echo "role=client"; echo "conflict=keep-both"; echo "root.A2=$WORK/poste2/A"; echo "channel=$ch"; printf '%s\n' "${extra[@]}"; } > "$WORK/poste2/cli.conf"
  echo "du poste 2" > "$WORK/poste2/A/p2.txt"
  echo "modifie entre-temps" > "$WORK/cli/A/c.txt"; rm -r "$WORK/cli/A/dir"
  start_hub "$WORK/hub.conf"; start_client "$WORK/cli.conf" "$@"; start_client2 "$@"

  wait_for "$T" all_have p2.txt "poste 2" && ok "fichier du client 2 recu par le client 1" || ko "p2.txt"
  wait_for "$T" all_have c.txt "entre-temps" && ok "modification hors ligne du client 1 recue par le client 2" || ko "c.txt"
  wait_for "$T" all_gone dir/deep.txt && ok "suppression hors ligne du client 1 (index garde)" || ko "dir/deep.txt"
  wait_for "$T" same "$WORK/cli/A/gros.bin" "$WORK/poste2/A/gros.bin" && ok "gros fichier relaye" || ko "gros.bin"

  echo "tour 1" > "$WORK/cli/A/tour.txt";       wait_for "$T" all_have tour.txt "tour 1" && ok "creation live client 1 -> client 2" || ko "tour 1"
  echo "tour 2" > "$WORK/poste2/A/tour.txt";    wait_for "$T" all_have tour.txt "tour 2" && ok "modification live client 2 -> client 1" || ko "tour 2"
  echo "tour 1" > "$WORK/cli/A/tour.txt";       wait_for "$T" all_have tour.txt "tour 1" && ok "retour au contenu precedent" || ko "retour tour 1"
  rm "$WORK/poste2/A/tour.txt";                 wait_for "$T" all_gone tour.txt && ok "suppression live client 2 -> client 1" || ko "suppression tour.txt"
  echo "recree" > "$WORK/cli/A/tour.txt";       wait_for "$T" all_have tour.txt "recree" && ok "recreation apres suppression" || ko "recreation"
  for i in $(seq 1 60); do echo "un $i" > "$WORK/cli/A/rafale1-$i.txt"; echo "deux $i" > "$WORK/poste2/A/rafale2-$i.txt"; done
  wait_for "$T" same_trees && ok "rafales croisees (120 fichiers)" || ko "rafales : arbres differents"
  no_copies && ok "aucun faux conflit" || ko "faux conflit"

  # hors ligne : le client 2 rattrape ce que le client 1 a fait sans lui
  sleep 17; stop_client2
  echo "sans le poste 2" > "$WORK/cli/A/p2.txt"; rm "$WORK/cli/A/rafale2-1.txt"; echo "v1 du 1" > "$WORK/cli/A/tour.txt"
  wait_for "$T" has "$WORK/hub/A/tour.txt" "v1 du 1"; wait_for "$T" gone "$WORK/hub/A/rafale2-1.txt"
  sleep 1.2; echo "v1 du 2" > "$WORK/poste2/A/tour.txt"    # meme fichier des deux cotes : vrai conflit
  start_client2 "$@"
  wait_for "$T" all_have p2.txt "sans le poste 2" && ok "modification rattrapee par le client 2" || ko "p2.txt hors ligne"
  wait_for "$T" all_gone rafale2-1.txt && ok "suppression rattrapee par le client 2" || ko "suppression hors ligne"
  wait_for "$T" copies_is "$WORK/hub/A" 1 && ok "conflit client 1 / client 2 garde sur le hub" || ko "copie de conflit"
  { has "$WORK/hub/A/tour.txt" "v1 du 1" && has "$WORK/cli/A/tour.txt" "v1 du 1"; } && ok "version du client 1 intacte" || ko "tour.txt ecrase"
  api /api/conflicts | grep -q '"count":1,"conflicts":\[{"root":"A2"' && ok "API : un seul conflit, attribue au client 2" || ko "API : $(api /api/conflicts)"
  api_post /api/conflicts/resolve '{"all":true,"keep":"theirs"}' | grep -q '"ok":true' && ok "resolution par l'API" || ko "resolution"
  wait_for "$T" all_have tour.txt "v1 du 2" && ok "version choisie recue par les deux clients" || ko "choix non relaye"
  wait_for "$T" no_copies && ok "copies retirees partout" || ko "copies restantes"
  wait_for "$T" same_trees && ok "trois dossiers identiques" || ko "arbres differents"
  [ "$(grep -c "syncignore modifie" "$WORK/hub.out")" -le 4 ] && ok "surveillance au repos (pas de boucle)" || ko "surveillance en boucle"
}

run_km() {
  echo "== clavier-souris entre deux clients, relaye par le hub (doublures : ni ecran ni souris reels)"
  local secret=ESSAI-SECRET-PARTAGE cp="$JAVA_OUT/classes:$JAVA_OUT/test:$JAVA_OUT/e2e"
  reset; hub_conf direct "secret=$secret" "km.enabled=true"; start_hub "$WORK/hub.conf"
  api /api/status | grep -q '"km":{"enabled":true' && ok "API : relais actif" || ko "API km"
  java -cp "$cp" cotransfert.KmRelayMain "$PORT" "$secret" actif | tee "$WORK/km.out" | grep -E "^  (OK|ECHEC)"
  [ "${PIPESTATUS[0]}" -eq 0 ] || ko "relais clavier-souris"
  grep -qE "copie de|key 65" "$WORK/hub.out" && ko "frappes ou texte dans le journal" || ok "ni frappe ni texte dans le journal du hub"
  reset; hub_conf direct "secret=$secret"; start_hub "$WORK/hub.conf"
  java -cp "$cp" cotransfert.KmRelayMain "$PORT" "$secret" inactif | grep -E "^  (OK|ECHEC)"
  [ "${PIPESTATUS[0]}" -eq 0 ] || ko "relais inactif par defaut"
}

mkdir -p "$JAVA_OUT/e2e"
javac --release 21 -cp "$JAVA_OUT/classes:$JAVA_OUT/test" -d "$JAVA_OUT/e2e" "$HERE/FakeDrimeMain.java" "$HERE/KmRelayMain.java" || exit 1
case "${1:-tout}" in
  direct) run_direct ;;
  secret) run_secret ;;
  disque) run_disque ;;
  drime) run_drime ;;
  syncignore) run_syncignore ;;
  migration) run_migration ;;
  km) run_km ;;
  deux) run_deux direct 30 --peer 127.0.0.1; run_deux disque 90 ;;
  sans-surveillance) run_sans_surveillance ;;
  tout) run_direct; run_secret; run_syncignore; run_migration; run_km; run_deux direct 30 --peer 127.0.0.1; run_deux disque 90; run_sans_surveillance; run_disque; run_drime ;;
esac
cleanup
echo "== journaux dans $WORK"
[ "$FAILS" -eq 0 ] && { echo "TOUT EST VERT"; exit 0; } || { echo "$FAILS ECHEC(S)"; exit 1; }
