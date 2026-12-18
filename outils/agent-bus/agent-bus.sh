#!/bin/sh
# ============================================================================
#  CoTransfert - agent-bus : faire executer un prompt d'agent IA sur un autre
#  poste, a travers un dossier synchronise par CoTransfert.
#
#    poste A :  agent-bus.sh ask --bus DIR "prompt"    depose un prompt signe
#    poste B :  agent-bus.sh run --bus DIR --work DIR  execute, signe la reponse
#               agent-bus.sh keygen                    cree la cle (un poste)
#
#  Prompts ET reponses sont signes (HMAC-SHA256) avec une cle connue des deux
#  postes seulement : ni le hub ni le canal ne peuvent injecter un prompt ou
#  falsifier une reponse. La cle ne doit JAMAIS etre dans le dossier synchronise.
#  Equivalent Windows : agent-bus.ps1 (meme format, interoperable).
#  Requis : sh POSIX, openssl. Voir README.md.
# ============================================================================
set -u
umask 077

VERSION=1
PROG=$(basename -- "$0")
CONF_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/cotransfert-agent-bus
STATE_ROOT=${XDG_STATE_HOME:-$HOME/.local/state}/cotransfert-agent-bus
TMPEXT=abtmp          # suffixe des fichiers en cours d'ecriture (exclu par .syncignore)

die()  { echo "$PROG: $*" >&2; exit 2; }
log()  { echo "$(date '+%H:%M:%S') $*" >&2; }
need_arg() { [ "$1" -ge 2 ] || die "valeur manquante pour $2"; }

command -v openssl >/dev/null 2>&1 || die "openssl est requis"

TMPD=$(mktemp -d) || die "mktemp impossible"
LOCK=
cleanup() { rm -rf "$TMPD"; [ -n "$LOCK" ] && rm -rf "$LOCK"; }
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- Outils -------------------------------------------------------------------

abs_dir() { (cd -- "$1" 2>/dev/null && pwd -P); }

valid_id() {
    case "$1" in ''|.*|*[!A-Za-z0-9._-]*) return 1 ;; esac
    [ ${#1} -le 80 ]
}

valid_uuid() {
    case "$1" in *[!0-9a-fA-F-]*) return 1 ;; esac
    [ ${#1} -eq 36 ]
}

new_uuid() { # UUID v4 aleatoire
    h=$(openssl rand -hex 16)
    printf '%s-%s-4%s-a%s-%s\n' "$(echo "$h" | cut -c1-8)" "$(echo "$h" | cut -c9-12)" \
        "$(echo "$h" | cut -c14-16)" "$(echo "$h" | cut -c18-20)" "$(echo "$h" | cut -c21-32)"
}

new_id() { printf '%s-%s\n' "$(date +%Y%m%d-%H%M%S)" "$(openssl rand -hex 4)"; }

load_key() { # $1 = fichier cle, $2 = dossier bus -> KEY
    [ -f "$1" ] || die "cle introuvable : $1 (la creer : $PROG keygen)"
    kd=$(abs_dir "$(dirname -- "$1")"); bd=$(abs_dir "$2")
    [ -n "$bd" ] || die "dossier bus introuvable : $2"
    case "$kd/" in "$bd"/*) die "la cle ne doit pas etre dans le dossier synchronise : $1" ;; esac
    KEY=$(tr -d ' \r\n' < "$1")
    case "$KEY" in ''|*[!0-9a-fA-F]*) die "cle invalide (hexadecimal attendu) : $1" ;; esac
    [ ${#KEY} -ge 64 ] || die "cle trop courte (32 octets minimum) : $1"
}

hmac() { # $1 = fichier -> empreinte hexadecimale (minuscules)
    openssl dgst -sha256 -mac HMAC -macopt "hexkey:$KEY" -r < "$1" | cut -d' ' -f1
}

# Format d'un message (prompt ou reponse), en octets exacts :
#   sig: <hmac hex du reste du fichier>\n
#   cotransfert-agent-bus: 1\n kind: prompt|result\n id: ..\n ts: ..\n
#   session: ..\n exit: ..\n \n <contenu>
seal() { # $1 kind $2 id $3 session $4 exit $5 fichier-contenu $6 fichier-sortie
    {
        printf 'cotransfert-agent-bus: %s\n' "$VERSION"
        printf 'kind: %s\nid: %s\nts: %s\nsession: %s\nexit: %s\n\n' "$1" "$2" "$(date +%s)" "$3" "$4"
        cat "$5"
    } > "$TMPD/seal"
    { printf 'sig: %s\n' "$(hmac "$TMPD/seal")"; cat "$TMPD/seal"; } > "$6"
}

hdr() { sed -n '/^$/q;p' "$TMPD/body" | sed -n "s/^$1: //p" | head -n 1; }

# Verifie un message ; contenu -> $TMPD/content, entetes -> H_TS H_SESSION H_EXIT.
open_msg() { # $1 fichier $2 kind attendu $3 id attendu ; echec : REASON
    REASON=
    sig=$(head -n 1 "$1" | tr -d '\r')
    case "$sig" in "sig: "*) sig=${sig#sig: } ;; *) REASON="pas de signature"; return 1 ;; esac
    tail -n +2 "$1" > "$TMPD/body"
    [ "$sig" = "$(hmac "$TMPD/body")" ] || { REASON="signature invalide"; return 1; }
    [ "$(hdr cotransfert-agent-bus)" = "$VERSION" ] || { REASON="version de format inconnue"; return 1; }
    [ "$(hdr kind)" = "$2" ] || { REASON="type de message inattendu"; return 1; }
    [ "$(hdr id)" = "$3" ] || { REASON="id signe different du nom du fichier"; return 1; }
    H_TS=$(hdr ts); H_SESSION=$(hdr session); H_EXIT=$(hdr exit)
    sed '1,/^$/d' "$TMPD/body" > "$TMPD/content"
}

# --- keygen ---------------------------------------------------------------------

cmd_keygen() {
    key=$CONF_DIR/key force= import=
    while [ $# -gt 0 ]; do case $1 in
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --force) force=1; shift ;;
        --import) import=1; shift ;;
        *) die "option inconnue : $1" ;;
    esac; done
    [ -e "$key" ] && [ -z "$force" ] && die "la cle existe deja : $key (--force pour la remplacer)"
    mkdir -p -- "$(dirname -- "$key")" || die "impossible de creer $(dirname -- "$key")"
    if [ -n "$import" ]; then
        echo "Coller la cle (64 caracteres hexadecimaux) puis Entree :" >&2
        IFS= read -r k || die "aucune cle lue"
        k=$(printf '%s' "$k" | tr -d ' \r\n')
        case "$k" in ''|*[!0-9a-fA-F]*) die "cle invalide" ;; esac
        [ ${#k} -ge 64 ] || die "cle trop courte"
    else
        k=$(openssl rand -hex 32)
    fi
    printf '%s\n' "$k" > "$key.$TMPEXT" && chmod 600 "$key.$TMPEXT" && mv -f "$key.$TMPEXT" "$key" \
        || die "ecriture impossible : $key"
    echo "Cle enregistree : $key" >&2
    if [ -z "$import" ]; then
        echo "A installer sur l'AUTRE poste (agent-bus keygen --import), par un moyen" >&2
        echo "qui ne passe PAS par le dossier synchronise ni par le hub :" >&2
        printf '%s\n' "$k"
    fi
}

# --- ask (poste A) --------------------------------------------------------------

cmd_ask() {
    bus=${AGENT_BUS:-} key=$CONF_DIR/key session= wait=1 keep= timeout=0 file=
    while [ $# -gt 0 ]; do case $1 in
        --bus) need_arg $# "$1"; bus=$2; shift 2 ;;
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --resume) need_arg $# "$1"; session=$2; shift 2 ;;
        -c|--continue) shift
            session=$(cat "$CONF_DIR/last-session" 2>/dev/null) || die "aucune session precedente" ;;
        -f|--file) need_arg $# "$1"; file=$2; shift 2 ;;
        --no-wait) wait=; shift ;;
        --keep) keep=1; shift ;;
        --timeout) need_arg $# "$1"; timeout=$2; shift 2 ;;
        --) shift; break ;;
        -*) die "option inconnue : $1" ;;
        *) break ;;
    esac; done
    [ -n "$bus" ] || die "--bus DIR (ou AGENT_BUS) est requis"
    [ -d "$bus" ] || die "dossier bus introuvable : $bus"
    load_key "$key" "$bus"
    [ -z "$session" ] || valid_uuid "$session" || die "session invalide : $session"
    case "$timeout" in *[!0-9]*|'') die "--timeout : nombre de secondes attendu" ;; esac

    if [ -n "$file" ]; then cp -- "$file" "$TMPD/prompt" || die "lecture impossible : $file"
    elif [ $# -gt 0 ]; then printf '%s\n' "$*" > "$TMPD/prompt"
    elif [ ! -t 0 ]; then cat > "$TMPD/prompt"
    else die "aucun prompt (argument, --file ou entree standard)"; fi
    [ -s "$TMPD/prompt" ] || die "prompt vide"

    mkdir -p "$bus/inbox" "$bus/outbox"
    id=$(new_id)
    seal prompt "$id" "$session" "" "$TMPD/prompt" "$bus/inbox/$id.$TMPEXT"
    mv -f "$bus/inbox/$id.$TMPEXT" "$bus/inbox/$id.md" || die "depot impossible"
    echo "prompt $id depose${session:+ (session $session)}" >&2
    if [ -z "$wait" ]; then printf '%s\n' "$id"; return 0; fi

    start=$(date +%s) seen=
    while :; do
        if [ -f "$bus/outbox/$id.md" ]; then break; fi
        if [ -f "$bus/outbox/$id.rejected" ]; then
            echo "$PROG: prompt refuse par l'autre poste : $(head -c 300 "$bus/outbox/$id.rejected")" >&2
            [ -n "$keep" ] || rm -f "$bus/inbox/$id.md"
            exit 3
        fi
        if [ -z "$seen" ] && [ -f "$bus/outbox/$id.running" ]; then
            seen=1; echo "pris en charge par l'autre poste..." >&2
        fi
        if [ "$timeout" -gt 0 ] && [ $(( $(date +%s) - start )) -ge "$timeout" ]; then
            echo "$PROG: pas de reponse apres ${timeout}s (le prompt reste dans inbox/)" >&2
            exit 124
        fi
        sleep 1
    done

    if ! open_msg "$bus/outbox/$id.md" result "$id"; then
        echo "$PROG: REPONSE REJETEE ($REASON) : elle n'a pas ete produite par l'autre poste" >&2
        exit 3
    fi
    cat "$TMPD/content"
    if valid_uuid "$H_SESSION"; then
        printf '%s\n' "$H_SESSION" > "$CONF_DIR/last-session"
        echo "session $H_SESSION (suite : $PROG ask -c ...)" >&2
    fi
    [ -n "$keep" ] || rm -f "$bus/inbox/$id.md"
    case "$H_EXIT" in ''|*[!0-9]*) exit 1 ;; *) exit "$H_EXIT" ;; esac
}

# --- run (poste B) --------------------------------------------------------------

run_agent() { # $1 fichier prompt, $2 session, $3 nouvelle session (1 ou vide)
    to=
    if [ "$timeout" -gt 0 ] && command -v timeout >/dev/null 2>&1; then to="timeout $timeout"; fi
    if [ -n "$agent_cmd" ]; then
        (cd -- "$work" && AGENT_BUS_ID=$id AGENT_BUS_SESSION=$2 $to sh -c "$agent_cmd") < "$1"
    else
        if [ -n "$3" ]; then sflag=--session-id; else sflag=--resume; fi
        (cd -- "$work" && $to claude -p "$sflag" "$2" --permission-mode "$mode" \
            --allowedTools "$tools") < "$1"
    fi
}

mark_done() { printf '%s\n' "$1" >> "$STATE/done"; }

reject() { # $1 id $2 raison
    log "REFUS $1 : $2"
    mark_done "$1"
    printf '%s\n' "$2" > "$bus/outbox/$1.$TMPEXT" && mv -f "$bus/outbox/$1.$TMPEXT" "$bus/outbox/$1.rejected"
}

handle() { # $1 fichier, $2 id
    id=$2
    if ! valid_id "$id"; then log "ignore (nom de fichier invalide) : $1"; mark_done "$id"; return; fi
    if ! open_msg "$1" prompt "$id"; then reject "$id" "$REASON"; return; fi
    now=$(date +%s)
    case "$H_TS" in ''|*[!0-9]*) reject "$id" "horodatage invalide"; return ;; esac
    [ $((now - H_TS)) -le "$max_age" ] || { reject "$id" "prompt trop ancien"; return; }
    [ $((H_TS - now)) -le 300 ] || { reject "$id" "horodatage dans le futur"; return; }
    if [ -z "$H_SESSION" ]; then session=$(new_uuid) fresh=1
    elif valid_uuid "$H_SESSION"; then session=$H_SESSION fresh=
    else reject "$id" "session invalide"; return; fi

    # Marque AVANT d'executer : un prompt ne tourne jamais deux fois (meme apres un arret brutal).
    mark_done "$id"
    : > "$bus/outbox/$id.running"
    cp "$TMPD/content" "$TMPD/prompt"
    log "execution $id (session $session)"
    run_agent "$TMPD/prompt" "$session" "$fresh" > "$TMPD/out" 2>&1
    code=$?
    seal result "$id" "$session" "$code" "$TMPD/out" "$bus/outbox/$id.$TMPEXT"
    mv -f "$bus/outbox/$id.$TMPEXT" "$bus/outbox/$id.md"
    rm -f "$bus/outbox/$id.running"
    log "termine $id (code $code)"
}

purge() { # reponses lues : le poste A a retire son prompt
    for f in "$bus"/outbox/*.md "$bus"/outbox/*.rejected; do
        [ -f "$f" ] || continue
        b=$(basename -- "$f"); i=${b%.*}
        [ -e "$bus/inbox/$i.md" ] && continue
        grep -qxF -- "$i" "$STATE/done" 2>/dev/null && rm -f "$f"
    done
}

cmd_run() {
    bus=${AGENT_BUS:-} work= key=$CONF_DIR/key agent_cmd=
    tools=${AGENT_BUS_TOOLS:-Read,Grep,Glob,Edit,Write} mode=acceptEdits
    max_age=86400 timeout=3600 once= interval=2
    while [ $# -gt 0 ]; do case $1 in
        --bus) need_arg $# "$1"; bus=$2; shift 2 ;;
        --work) need_arg $# "$1"; work=$2; shift 2 ;;
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --tools) need_arg $# "$1"; tools=$2; shift 2 ;;
        --permission-mode) need_arg $# "$1"; mode=$2; shift 2 ;;
        --agent-cmd) need_arg $# "$1"; agent_cmd=$2; shift 2 ;;
        --max-age) need_arg $# "$1"; max_age=$2; shift 2 ;;
        --timeout) need_arg $# "$1"; timeout=$2; shift 2 ;;
        --interval) need_arg $# "$1"; interval=$2; shift 2 ;;
        --once) once=1; shift ;;
        *) die "option inconnue : $1" ;;
    esac; done
    [ -n "$bus" ] || die "--bus DIR (ou AGENT_BUS) est requis"
    [ -d "$bus" ] || die "dossier bus introuvable : $bus"
    [ -n "$work" ] || die "--work DIR (dossier ou l'agent travaille) est requis"
    work=$(abs_dir "$work") || die "dossier de travail introuvable"
    [ -n "$work" ] || die "dossier de travail introuvable"
    for v in "$max_age" "$timeout" "$interval"; do
        case "$v" in ''|*[!0-9]*) die "nombre de secondes attendu : $v" ;; esac
    done
    case "$mode" in bypassPermissions) die "--permission-mode bypassPermissions est refuse" ;; esac
    if [ -z "$agent_cmd" ]; then command -v claude >/dev/null 2>&1 || die "claude introuvable (ou --agent-cmd)"; fi
    load_key "$key" "$bus"

    STATE=$STATE_ROOT/$(printf '%s' "$(abs_dir "$bus")" | cksum | cut -d' ' -f1)
    mkdir -p "$STATE" "$bus/inbox" "$bus/outbox"
    touch "$STATE/done"
    if ! mkdir "$STATE/run.lock" 2>/dev/null; then
        pid=$(cat "$STATE/run.lock/pid" 2>/dev/null)
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            die "un runner tourne deja sur ce bus (pid $pid)"
        fi
        rm -rf "$STATE/run.lock"; mkdir "$STATE/run.lock" || die "verrou impossible"
    fi
    LOCK=$STATE/run.lock
    echo $$ > "$LOCK/pid"

    log "runner pret : bus=$bus travail=$work${agent_cmd:+ agent=$agent_cmd}"
    [ -z "$agent_cmd" ] && log "outils autorises : $tools (mode $mode)"
    while :; do
        for p in "$bus"/inbox/*.md; do
            [ -f "$p" ] || continue
            i=$(basename -- "$p" .md)
            grep -qxF -- "$i" "$STATE/done" && continue
            handle "$p" "$i"
        done
        purge
        [ -n "$once" ] && break
        sleep "$interval"
    done
}

usage() {
    cat >&2 <<EOF
Usage :
  $PROG keygen [--key FICHIER] [--import] [--force]
  $PROG ask    --bus DIR [-c | --resume SESSION] [--file F | "prompt"] [--no-wait] [--keep] [--timeout S]
  $PROG run    --bus DIR --work DIR [--tools LISTE] [--permission-mode MODE]
               [--agent-cmd CMD] [--timeout S] [--max-age S] [--interval S] [--once]
Cle par defaut : $CONF_DIR/key   (AGENT_BUS=DIR remplace --bus)
EOF
    exit 2
}

[ $# -ge 1 ] || usage
sub=$1; shift
case "$sub" in
    keygen) cmd_keygen "$@" ;;
    ask)    cmd_ask "$@" ;;
    run)    cmd_run "$@" ;;
    -h|--help|help) usage ;;
    *) usage ;;
esac
