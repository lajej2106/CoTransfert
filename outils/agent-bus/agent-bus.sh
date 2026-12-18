#!/bin/sh
# ============================================================================
#  CoTransfert - agent-bus : faire executer un prompt d'agent IA sur un autre
#  poste, a travers un dossier synchronise par CoTransfert.
#
#    poste A :  agent-bus.sh chat                terminal interactif, en direct
#               agent-bus.sh ask "prompt"         un prompt, une reponse (scripts)
#    poste B :  agent-bus.sh run --work DIR       execute, signe la reponse
#               agent-bus.sh keygen               cree la cle (un poste)
#
#  Le bus est TOUJOURS <dossier du projet>/.agent-bus, dans le dossier
#  synchronise. Sur le poste A, il est cherche en remontant depuis le dossier
#  courant (comme .git), ou donne par --work.
#
#  Prompts ET reponses sont signes (HMAC-SHA256) avec une cle connue des deux
#  postes seulement : ni le hub ni le canal ne peuvent injecter un prompt ou
#  falsifier une reponse. La cle ne doit JAMAIS etre dans le dossier synchronise.
#  Equivalent Windows : agent-bus.ps1 (meme format, interoperable).
#  Requis : sh POSIX, openssl ; jq sur le poste B pour l'affichage en direct
#  de Claude Code. Voir README.md.
# ============================================================================
set -u
umask 077

VERSION=1
PROG=$(basename -- "$0")
CONF_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/cotransfert-agent-bus
STATE_ROOT=${XDG_STATE_HOME:-$HOME/.local/state}/cotransfert-agent-bus
TMPEXT=abtmp          # suffixe des fichiers en cours d'ecriture (exclu par .syncignore)
BUS_NAME=.agent-bus   # le bus : toujours <dossier du projet>/.agent-bus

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

hmac_stdin() { openssl dgst -sha256 -mac HMAC -macopt "hexkey:$KEY" -r | cut -d' ' -f1; }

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


# --- Flux en direct ---------------------------------------------------------------
# outbox/<id>.stream : une ligne par evenement de l'agent, chacune signee :
#   <hmac de "stream\n<id>\n<n>\n<texte>"> <n> <texte>
# Le poste A n'affiche une ligne qu'une fois verifiee, et dans l'ordre (n = 1, 2...).

stream_sig() { printf 'stream\n%s\n%s\n%s' "$1" "$2" "$3" | hmac_stdin; }

stream_writer() { # $1 id, $2 fichier : lignes de texte -> enregistrements signes, a la suite
    n=0
    [ -f "$2" ] && n=$(wc -l < "$2" | tr -d ' ')
    while IFS= read -r l || [ -n "$l" ]; do
        l=$(printf '%s' "$l" | tr -d '\r')
        n=$((n + 1))
        printf '%s %s %s\n' "$(stream_sig "$1" "$n" "$l")" "$n" "$l" >> "$2"
    done
}

# Sortie stream-json de Claude Code -> lignes lisibles, facon Claude Code.
JQ_RENDER='
def short: tostring | gsub("[\r\n\t]+"; " ") | if length > 160 then .[0:160] + " ..." else . end;
def arg: (.command // .file_path // .pattern // .path // .url // .query // .description // .) | short;
fromjson? |
if .type == "assistant" then
    (.message.content[]? |
     if .type == "text" then .text + "\n"
     elif .type == "tool_use" then "● " + .name + "(" + (.input | arg) + ")"
     else empty end)
elif .type == "user" then
    (.message.content[]? | select(type == "object" and .type == "tool_result") |
     "  ⎿  " + ((.content | if type == "array" then map(.text? // "") | join(" ") else tostring end) | short)
     + (if .is_error then "  (erreur)" else "" end))
elif .type == "result" and (.is_error // false) then "erreur : " + ((.result // .subtype) | tostring)
else empty end'

# Affichage sur le terminal : retire les caracteres de controle (sequences
# d'echappement comprises) venus de l'autre poste.
sanitize() { tr -d '\000-\010\013-\037\177'; }

nap() { sleep 0.3 2>/dev/null || sleep 1; }

# --- ask / chat (poste A) -----------------------------------------------------------

ask_send() { # $TMPD/prompt -> inbox/<id>.md ; fixe id
    mkdir -p "$bus/inbox" "$bus/outbox"
    id=$(new_id)
    seal prompt "$id" "$session" "" "$TMPD/prompt" "$bus/inbox/$id.$TMPEXT"
    mv -f "$bus/inbox/$id.$TMPEXT" "$bus/inbox/$id.md" || die "depot impossible"
}

ask_cancel() { # demande signee d'interruption
    [ -e "$bus/inbox/$id.cancel" ] && return 0
    seal cancel "$id" "" "" /dev/null "$bus/inbox/$id.cancel.$TMPEXT" &&
        mv -f "$bus/inbox/$id.cancel.$TMPEXT" "$bus/inbox/$id.cancel"
}

ask_clean() { [ -n "$keep" ] || rm -f "$bus/inbox/$id.md" "$bus/inbox/$id.cancel"; }

show_stream() { # affiche les nouvelles lignes verifiees de outbox/<id>.stream
    f=$bus/outbox/$id.stream
    [ -f "$f" ] && [ -z "$stream_bad" ] || return 0
    tail -n +$((shown + 1)) "$f" > "$TMPD/st" 2>/dev/null || return 0
    while IFS= read -r rec; do          # une derniere ligne incomplete n'est pas lue
        s=${rec%% *}; rest=${rec#* }; n=${rest%% *}; text=${rest#* }
        [ "$n" = "$((shown + 1))" ] || break
        if [ "$s" != "$(stream_sig "$id" "$n" "$text")" ]; then
            stream_fail=$((stream_fail + 1))
            if [ "$stream_fail" -ge 3 ]; then
                stream_bad=1
                echo "$PROG: FLUX REJETE (signature invalide) : affichage en direct arrete" >&2
            fi
            break
        fi
        stream_fail=0
        printf '%s\n' "$text" | sanitize
        shown=$n
    done < "$TMPD/st"
}

ask_wait() { # attend la reponse de $id ; code de retour = code de l'agent
    start=$(date +%s) seen= shown=0 stream_bad= stream_fail=0 INTR=0 asked=
    while :; do
        [ -n "$live" ] && show_stream
        [ -f "$bus/outbox/$id.md" ] && break
        if [ -f "$bus/outbox/$id.rejected" ]; then
            echo "$PROG: prompt refuse par l'autre poste : $(head -c 300 "$bus/outbox/$id.rejected" | sanitize)" >&2
            ask_clean; return 3
        fi
        if [ -z "$seen" ] && [ "$shown" -eq 0 ] && [ -f "$bus/outbox/$id.running" ]; then
            seen=1; echo "pris en charge par l'autre poste..." >&2
        fi
        if [ "$INTR" -ge 2 ]; then
            echo "$PROG: attente abandonnee (l'agent tourne peut-etre encore sur l'autre poste)" >&2
            return 130
        fi
        if [ "$INTR" -ge 1 ] && [ -z "$asked" ]; then
            asked=1; ask_cancel
            echo "interruption demandee a l'autre poste (Ctrl-C encore : ne plus attendre)" >&2
        fi
        if [ "$timeout" -gt 0 ] && [ $(( $(date +%s) - start )) -ge "$timeout" ]; then
            echo "$PROG: pas de reponse apres ${timeout}s (le prompt reste dans inbox/)" >&2
            return 124
        fi
        nap
    done
    [ -n "$live" ] && show_stream
    if ! open_msg "$bus/outbox/$id.md" result "$id"; then
        echo "$PROG: REPONSE REJETEE ($REASON) : elle n'a pas ete produite par l'autre poste" >&2
        return 3
    fi
    if [ "$shown" -eq 0 ] || [ -n "$stream_bad" ]; then
        if [ -t 1 ]; then sanitize < "$TMPD/content"; else cat "$TMPD/content"; fi
    fi                                      # sinon : deja affiche en direct
    if valid_uuid "$H_SESSION"; then
        session=$H_SESSION
        printf '%s\n' "$session" > "$CONF_DIR/last-session"
    fi
    ask_clean
    case "$H_EXIT" in ''|*[!0-9]*) return 1 ;; *) return "$H_EXIT" ;; esac
}

find_work() { # premier dossier contenant .agent-bus, en remontant depuis le dossier courant
    d=$(pwd -P)
    while :; do
        [ -d "$d/$BUS_NAME" ] && { printf '%s\n' "$d"; return 0; }
        [ "$d" = / ] && return 1
        d=$(dirname -- "$d")
    done
}

set_bus() { # $1 = dossier du projet (vide : recherche) -> work, bus
    if [ -n "$1" ]; then
        work=$(abs_dir "$1")
        [ -n "$work" ] || die "dossier du projet introuvable : $1"
    else
        work=$(find_work) || die "aucun dossier $BUS_NAME ici ni au-dessus : lancer depuis le dossier du projet, ou --work DIR"
    fi
    bus=$work/$BUS_NAME
    mkdir -p "$bus/inbox" "$bus/outbox" || die "impossible de creer $bus"
    [ -f "$bus/.gitignore" ] || printf '*\n' > "$bus/.gitignore"     # hors de git, lui compris
    si=$work/.cotransfert/.syncignore
    if [ -f "$si" ] && ! grep -q 'abtmp' "$si"; then
        log "attention : ajouter la ligne *.abtmp a $si (fichiers en cours d'ecriture)"
    fi
}

no_bus_opt() { die "--bus n'existe plus : le bus est toujours <projet>/$BUS_NAME (--work DIR)"; }

ask_checks() {
    set_bus "$wopt"
    load_key "$key" "$bus"
    [ -z "$session" ] || valid_uuid "$session" || die "session invalide : $session"
    case "$timeout" in *[!0-9]*|'') die "--timeout : nombre de secondes attendu" ;; esac
}

last_session() { cat "$CONF_DIR/last-session" 2>/dev/null || die "aucune session precedente"; }

cmd_ask() {
    wopt= key=$CONF_DIR/key session= wait=1 keep= timeout=0 file= live=
    [ -t 1 ] && live=1
    while [ $# -gt 0 ]; do case $1 in
        --work) need_arg $# "$1"; wopt=$2; shift 2 ;;
        --bus) no_bus_opt ;;
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --resume) need_arg $# "$1"; session=$2; shift 2 ;;
        -c|--continue) shift; session=$(last_session) || exit 2 ;;
        -f|--file) need_arg $# "$1"; file=$2; shift 2 ;;
        --no-wait) wait=; shift ;;
        --keep) keep=1; shift ;;
        --timeout) need_arg $# "$1"; timeout=$2; shift 2 ;;
        --live) live=1; shift ;;
        --no-live) live=; shift ;;
        --) shift; break ;;
        -*) die "option inconnue : $1" ;;
        *) break ;;
    esac; done
    ask_checks

    if [ -n "$file" ]; then cp -- "$file" "$TMPD/prompt" || die "lecture impossible : $file"
    elif [ $# -gt 0 ]; then printf '%s\n' "$*" > "$TMPD/prompt"
    elif [ ! -t 0 ]; then cat > "$TMPD/prompt"
    else die "aucun prompt (argument, --file ou entree standard)"; fi
    [ -s "$TMPD/prompt" ] || die "prompt vide"

    ask_send
    echo "prompt $id depose${session:+ (session $session)}" >&2
    if [ -z "$wait" ]; then printf '%s\n' "$id"; return 0; fi
    trap 'INTR=$((INTR + 1))' INT
    ask_wait; rc=$?
    [ -n "$session" ] && echo "session $session (suite : $PROG ask -c ...)" >&2
    exit "$rc"
}

cmd_chat() {
    wopt= key=$CONF_DIR/key session= keep= timeout=0 live=1
    while [ $# -gt 0 ]; do case $1 in
        --work) need_arg $# "$1"; wopt=$2; shift 2 ;;
        --bus) no_bus_opt ;;
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --resume) need_arg $# "$1"; session=$2; shift 2 ;;
        -c|--continue) shift; session=$(last_session) || exit 2 ;;
        --timeout) need_arg $# "$1"; timeout=$2; shift 2 ;;
        *) die "option inconnue : $1" ;;
    esac; done
    ask_checks
    [ -t 0 ] || die "chat est interactif (pour un script : $PROG ask)"

    echo "agent-bus chat - $work${session:+ - session $session}"
    echo "Entree envoie (ligne finie par \\ : a suivre), /new nouvelle session, /session, /exit."
    echo "Ctrl-C pendant une reponse : interrompt l'agent sur l'autre poste."
    while :; do
        trap 'echo; exit 130' INT
        printf '\n> '
        IFS= read -r line || { echo; break; }
        buf=
        while :; do
            case "$line" in
                *\\) buf="$buf${line%\\}
"; printf '  '; IFS= read -r line || break ;;
                *) buf="$buf$line"; break ;;
            esac
        done
        case "$buf" in
            '') continue ;;
            /exit|/quit) break ;;
            /new) session=; echo "nouvelle session au prochain prompt"; continue ;;
            /session) echo "session : ${session:-nouvelle}"; continue ;;
        esac
        printf '%s\n' "$buf" > "$TMPD/prompt"
        ask_send
        echo
        INTR=0; trap 'INTR=$((INTR + 1))' INT
        ask_wait; rc=$?
        [ "$rc" -eq 0 ] || echo "(code $rc)" >&2
    done
}

# --- run (poste B) --------------------------------------------------------------

run_agent() { # $1 fichier prompt, $2 session, $3 nouvelle session (1 ou vide) ; -> $TMPD/out, RC
    to=
    if [ "$timeout" -gt 0 ] && command -v timeout >/dev/null 2>&1; then to="timeout $timeout"; fi
    if [ -n "$3" ]; then sflag=--session-id; else sflag=--resume; fi
    st=$bus/outbox/$id.stream
    rm -f "$TMPD/rc" "$TMPD/pid" "$TMPD/out" "$TMPD/raw" "$TMPD/err" "$TMPD/shown"
    if [ -n "$agent_cmd" ]; then
        # Autre agent : sa sortie (standard + erreur) part en direct, ligne a ligne.
        (
            { (cd -- "$work" && AGENT_BUS_ID=$id AGENT_BUS_SESSION=$2 exec $to sh -c "$agent_cmd") < "$1" 2>&1 &
              echo $! > "$TMPD/pid"; wait $!; echo $? > "$TMPD/rc"; } |
            tee "$TMPD/out" | stream_writer "$id" "$st"
        ) &
    elif [ -n "$live" ]; then
        (
            { (cd -- "$work" && exec $to claude -p "$sflag" "$2" --permission-mode "$mode" \
                  --allowedTools "$tools" --disallowedTools "Read(./$BUS_NAME/**)" "Edit(./$BUS_NAME/**)" \
                  "Read(/$kdir/**)" "Edit(/$kdir/**)" --output-format stream-json --verbose) < "$1" 2> "$TMPD/err" &
              echo $! > "$TMPD/pid"; wait $!; echo $? > "$TMPD/rc"; } |
            tee "$TMPD/raw" | jq -R -r --unbuffered "$JQ_RENDER" 2>/dev/null |
            tee "$TMPD/shown" | stream_writer "$id" "$st"
        ) &
    else
        (
            (cd -- "$work" && exec $to claude -p "$sflag" "$2" --permission-mode "$mode" \
                --allowedTools "$tools" --disallowedTools "Read(./$BUS_NAME/**)" "Edit(./$BUS_NAME/**)" \
                "Read(/$kdir/**)" "Edit(/$kdir/**)") < "$1" > "$TMPD/out" 2>&1 &
            echo $! > "$TMPD/pid"; wait $!; echo $? > "$TMPD/rc"
        ) &
    fi
    job=$! cancelled=
    while kill -0 "$job" 2>/dev/null; do
        if [ -z "$cancelled" ] && [ -f "$bus/inbox/$id.cancel" ]; then
            if open_msg "$bus/inbox/$id.cancel" cancel "$id"; then
                cancelled=1; log "interruption demandee par l'autre poste : $id"
                [ -f "$TMPD/pid" ] && kill -TERM "$(cat "$TMPD/pid")" 2>/dev/null
            else
                cancelled=ignored; log "demande d'interruption ignoree ($REASON) : $id"
            fi
        fi
        sleep 1
    done
    wait "$job"
    RC=$(cat "$TMPD/rc" 2>/dev/null); case "$RC" in ''|*[!0-9]*) RC=1 ;; esac
    if [ -z "$agent_cmd" ] && [ -n "$live" ]; then
        # Reponse signee : le texte final de l'agent, puis sa sortie d'erreur.
        jq -R -r 'fromjson? | select(.type == "result") | .result // empty' "$TMPD/raw" > "$TMPD/out" 2>/dev/null
        [ -s "$TMPD/out" ] || cp "$TMPD/shown" "$TMPD/out" 2>/dev/null
        if [ -s "$TMPD/err" ]; then
            cat "$TMPD/err" >> "$TMPD/out"
            stream_writer "$id" "$st" < "$TMPD/err"     # visible aussi en direct
        fi
    fi
    [ -f "$TMPD/out" ] || : > "$TMPD/out"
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
    run_agent "$TMPD/prompt" "$session" "$fresh"
    seal result "$id" "$session" "$RC" "$TMPD/out" "$bus/outbox/$id.$TMPEXT"
    mv -f "$bus/outbox/$id.$TMPEXT" "$bus/outbox/$id.md"
    rm -f "$bus/outbox/$id.running"
    log "termine $id (code $RC)"
}

purge() { # reponses lues : le poste A a retire son prompt
    for f in "$bus"/outbox/*.md "$bus"/outbox/*.rejected "$bus"/outbox/*.stream "$bus"/outbox/*.running; do
        [ -f "$f" ] || continue
        b=$(basename -- "$f"); i=${b%.*}
        [ -e "$bus/inbox/$i.md" ] && continue
        grep -qxF -- "$i" "$STATE/done" 2>/dev/null && rm -f "$f"
    done
}

cmd_run() {
    work= key=$CONF_DIR/key agent_cmd=
    tools=${AGENT_BUS_TOOLS:-Read,Grep,Glob,Edit,Write} mode=acceptEdits
    max_age=86400 timeout=3600 once= interval=2 live=auto
    while [ $# -gt 0 ]; do case $1 in
        --bus) no_bus_opt ;;
        --work) need_arg $# "$1"; work=$2; shift 2 ;;
        --key) need_arg $# "$1"; key=$2; shift 2 ;;
        --tools) need_arg $# "$1"; tools=$2; shift 2 ;;
        --permission-mode) need_arg $# "$1"; mode=$2; shift 2 ;;
        --agent-cmd) need_arg $# "$1"; agent_cmd=$2; shift 2 ;;
        --max-age) need_arg $# "$1"; max_age=$2; shift 2 ;;
        --timeout) need_arg $# "$1"; timeout=$2; shift 2 ;;
        --interval) need_arg $# "$1"; interval=$2; shift 2 ;;
        --no-live) live=; shift ;;
        --once) once=1; shift ;;
        *) die "option inconnue : $1" ;;
    esac; done
    [ -n "$work" ] || die "--work DIR (dossier du projet, ou l'agent travaille) est requis"
    for v in "$max_age" "$timeout" "$interval"; do
        case "$v" in ''|*[!0-9]*) die "nombre de secondes attendu : $v" ;; esac
    done
    case "$mode" in bypassPermissions) die "--permission-mode bypassPermissions est refuse" ;; esac
    if [ -z "$agent_cmd" ]; then command -v claude >/dev/null 2>&1 || die "claude introuvable (ou --agent-cmd)"; fi
    if [ "$live" = auto ]; then
        if command -v jq >/dev/null 2>&1; then live=1; else live=; fi
    fi
    set_bus "$work"
    load_key "$key" "$bus"
    # L'agent travaille dans le projet, a cote du bus : il n'a le droit ni de
    # lire ou modifier le bus, ni de lire la cle.
    kdir=$(abs_dir "$(dirname -- "$key")")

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

    log "runner pret : projet=$work (bus $BUS_NAME)${agent_cmd:+ agent=$agent_cmd}"
    if [ -z "$agent_cmd" ]; then
        log "outils autorises : $tools (mode $mode)"
        [ -n "$live" ] || log "affichage en direct desactive (jq absent ou --no-live)"
    fi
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
  $PROG chat   [--work DIR] [-c | --resume SESSION] [--timeout S]
  $PROG ask    [--work DIR] [-c | --resume SESSION] [--file F | "prompt"]
               [--no-wait] [--keep] [--timeout S] [--live | --no-live]
  $PROG run    --work DIR [--tools LISTE] [--permission-mode MODE]
               [--agent-cmd CMD] [--timeout S] [--max-age S] [--interval S]
               [--no-live] [--once]
Bus : toujours <projet>/$BUS_NAME ; ask et chat le cherchent en remontant
depuis le dossier courant si --work n'est pas donne.
Cle par defaut : $CONF_DIR/key
EOF
    exit 2
}

[ $# -ge 1 ] || usage
sub=$1; shift
case "$sub" in
    keygen) cmd_keygen "$@" ;;
    chat)   cmd_chat "$@" ;;
    ask)    cmd_ask "$@" ;;
    run)    cmd_run "$@" ;;
    -h|--help|help) usage ;;
    *) usage ;;
esac
