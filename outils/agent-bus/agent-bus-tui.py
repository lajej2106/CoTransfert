#!/usr/bin/env python3
# ============================================================================
#  CoTransfert - agent-bus-tui : terminal plein ecran (facon Claude Code) pour
#  piloter, depuis le poste A, l'agent IA qui tourne sur le poste B.
#
#    poste B :  agent-bus.sh run --work DIR             (inchange)
#    poste A :  agent-bus-tui.py [--work DIR] [-c | --resume SESSION]
#
#  Le bus est toujours <dossier du projet>/.agent-bus ; sans --work, il est
#  cherche en remontant depuis le dossier courant (comme .git).
#
#  Meme format que agent-bus.sh : prompts, reponses, flux en direct et demandes
#  d'interruption signes HMAC-SHA256 avec la cle partagee (jamais dans le
#  dossier synchronise). Python 3.8+, bibliotheque standard seulement (curses :
#  Linux, macOS, WSL). Voir README.md.
# ============================================================================
import argparse
import curses
import hashlib
import hmac
import json
import locale
import os
import re
import secrets
import sys
import time
import unicodedata

VERSION = "1"
TMPEXT = ".abtmp"
BUS_NAME = ".agent-bus"
CONF_DIR = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"),
                        "cotransfert-agent-bus")
STATE_DIR = os.path.join(os.environ.get("XDG_STATE_HOME") or os.path.expanduser("~/.local/state"),
                         "cotransfert-agent-bus")
HISTORY_MAX = 500           # prompts gardes d'un lancement a l'autre
BELL_AFTER = 10             # signal sonore si la reponse a pris plus de S secondes
POLL = 0.3                  # lecture du bus (s)
SPIN = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
CTRL = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f]")
UUID = re.compile(r"^[0-9a-fA-F-]{36}$")


class BusError(Exception):
    pass


def clean(s):
    """Retire les caracteres de controle (sequences d'echappement comprises)."""
    return CTRL.sub("", s.replace("\t", "    "))


# --- Protocole (identique a agent-bus.sh) -------------------------------------------

def load_key(path, bus):
    if not os.path.isfile(path):
        raise BusError("cle introuvable : %s (la creer : agent-bus.sh keygen)" % path)
    kd = os.path.realpath(os.path.dirname(os.path.abspath(path)))
    bd = os.path.realpath(bus)
    if (kd + os.sep).startswith(bd.rstrip(os.sep) + os.sep):
        raise BusError("la cle ne doit pas etre dans le dossier synchronise : %s" % path)
    with open(path, encoding="ascii", errors="replace") as f:
        hexkey = "".join(f.read().split())
    if not re.fullmatch(r"[0-9a-fA-F]{64,}", hexkey) or len(hexkey) % 2:
        raise BusError("cle invalide (64 caracteres hexadecimaux minimum) : %s" % path)
    return bytes.fromhex(hexkey)


def find_work(start):
    d = os.path.realpath(start)
    while True:
        if os.path.isdir(os.path.join(d, BUS_NAME)):
            return d
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def open_bus(work_opt):
    """-> (dossier du projet, dossier du bus), bus cree au besoin."""
    if work_opt:
        work = os.path.realpath(work_opt)
        if not os.path.isdir(work):
            raise BusError("dossier du projet introuvable : %s" % work_opt)
    else:
        work = find_work(os.getcwd())
        if not work:
            raise BusError("aucun dossier %s ici ni au-dessus : lancer depuis le dossier du projet, "
                           "ou --work DIR" % BUS_NAME)
    bus = os.path.join(work, BUS_NAME)
    for d in ("inbox", "outbox"):
        os.makedirs(os.path.join(bus, d), exist_ok=True)
    gi = os.path.join(bus, ".gitignore")
    if not os.path.exists(gi):
        with open(gi, "w") as f:
            f.write("*\n")                 # hors de git, lui compris
    return work, bus


class Bus:
    def __init__(self, path, key):
        self.path = path
        self.key = key
        self.inbox = os.path.join(path, "inbox")
        self.outbox = os.path.join(path, "outbox")

    def mac(self, data):
        return hmac.new(self.key, data, hashlib.sha256).hexdigest()

    @staticmethod
    def write_atomic(path, data):
        tmp = path + TMPEXT
        with open(tmp, "wb") as f:
            f.write(data)
        os.replace(tmp, path)

    def seal(self, kind, mid, session, exit_code, content):
        body = ("cotransfert-agent-bus: %s\nkind: %s\nid: %s\nts: %d\nsession: %s\nexit: %s\n\n"
                % (VERSION, kind, mid, int(time.time()), session, exit_code)).encode() + content
        return b"sig: " + self.mac(body).encode() + b"\n" + body

    def open_msg(self, path, kind, mid):
        """-> (None, entetes, contenu) ou (raison, None, None)"""
        with open(path, "rb") as f:
            data = f.read()
        nl = data.find(b"\n")
        if nl < 0 or not data.startswith(b"sig: "):
            return "pas de signature", None, None
        sig = data[5:nl].rstrip(b"\r").decode("ascii", "replace")
        body = data[nl + 1:]
        if not hmac.compare_digest(sig, self.mac(body)):
            return "signature invalide", None, None
        end = body.find(b"\n\n")
        if end < 0:
            return "entete incomplete", None, None
        hdr = {}
        for line in body[:end].decode("utf-8", "replace").split("\n"):
            k, sep, v = line.partition(":")
            if sep and k not in hdr:
                hdr[k] = v[1:] if v.startswith(" ") else v
        if hdr.get("cotransfert-agent-bus") != VERSION:
            return "version de format inconnue", None, None
        if hdr.get("kind") != kind:
            return "type de message inattendu", None, None
        if hdr.get("id") != mid:
            return "id signe different du nom du fichier", None, None
        return None, hdr, body[end + 2:]

    def stream_sig(self, mid, n, text):
        return self.mac(b"stream\n" + mid.encode() + b"\n" + n + b"\n" + text)

    def send(self, prompt, session):
        os.makedirs(self.inbox, exist_ok=True)
        os.makedirs(self.outbox, exist_ok=True)
        mid = "%s-%s" % (time.strftime("%Y%m%d-%H%M%S"), secrets.token_hex(4))
        self.write_atomic(os.path.join(self.inbox, mid + ".md"),
                          self.seal("prompt", mid, session, "", prompt.encode("utf-8")))
        return mid

    def cancel(self, mid):
        p = os.path.join(self.inbox, mid + ".cancel")
        if not os.path.exists(p):
            self.write_atomic(p, self.seal("cancel", mid, "", "", b""))

    def clean(self, mid):
        for ext in (".md", ".cancel"):
            try:
                os.remove(os.path.join(self.inbox, mid + ext))
            except OSError:
                pass


class Job:
    """Un prompt depose, suivi jusqu'a sa reponse."""

    def __init__(self, bus, mid):
        self.bus, self.id = bus, mid
        self.started = time.time()
        self.state = "sent"             # sent -> running -> done
        self.shown = 0                  # lignes du flux verifiees et affichees
        self.offset = 0
        self.fails = 0
        self.stream_bad = False
        self.cancelled = False
        self.result_seen = None         # instant ou la reponse est apparue
        self.last_size = -1

    def _read_stream(self, ev):
        p = os.path.join(self.bus.outbox, self.id + ".stream")
        if self.stream_bad or not os.path.exists(p):
            return
        try:
            with open(p, "rb") as f:
                f.seek(self.offset)
                data = f.read()
        except OSError:
            return
        pos = 0
        while True:
            nl = data.find(b"\n", pos)
            if nl < 0:
                break                   # derniere ligne incomplete : au prochain tour
            parts = data[pos:nl].split(b" ", 2)
            ok = len(parts) == 3 and parts[1] == str(self.shown + 1).encode() and \
                hmac.compare_digest(parts[0].decode("ascii", "replace"),
                                    self.bus.stream_sig(self.id, parts[1], parts[2]))
            if not ok:
                self.fails += 1
                if self.fails >= 3:
                    self.stream_bad = True
                    ev.append(("stream_bad",))
                return
            self.fails = 0
            self.shown += 1
            self.offset += nl + 1 - pos
            pos = nl + 1
            ev.append(("line", parts[2].decode("utf-8", "replace")))

    def poll(self):
        ev = []
        self._read_stream(ev)
        if self.state == "sent" and (self.shown or
                                     os.path.exists(os.path.join(self.bus.outbox, self.id + ".running"))):
            self.state = "running"
        res = os.path.join(self.bus.outbox, self.id + ".md")
        if os.path.exists(res):
            # Le flux et la reponse peuvent arriver dans le desordre : on laisse
            # le flux se stabiliser un instant avant de conclure.
            st = os.path.join(self.bus.outbox, self.id + ".stream")
            size = os.path.getsize(st) if os.path.exists(st) else 0
            now = time.time()
            if self.result_seen is None:
                self.result_seen = now
            settled = size == self.last_size and size == self.offset
            self.last_size = size
            if not (self.stream_bad or self.shown == 0 or settled) and now - self.result_seen < 3:
                return ev
            err, hdr, content = self.bus.open_msg(res, "result", self.id)
            self.state = "done"
            ev.append(("result", err, hdr, content))
            return ev
        rej = os.path.join(self.bus.outbox, self.id + ".rejected")
        if os.path.exists(rej):
            with open(rej, "rb") as f:
                why = clean(f.read(300).decode("utf-8", "replace")).strip()
            self.state = "done"
            ev.append(("rejected", why))
        return ev


# --- Mise en page ---------------------------------------------------------------------

def cwidth(c):
    if c < "\x7f":
        return 1
    if unicodedata.category(c) in ("Mn", "Me", "Cf"):
        return 0
    return 2 if unicodedata.east_asian_width(c) in ("W", "F") else 1


def swidth(s):
    return sum(cwidth(c) for c in s)


def wrap(text, width, indent=0):
    """Coupe une ligne logique en lignes d'au plus width colonnes (retrait des suites)."""
    width = max(width, 4)
    if indent >= width - 2:
        indent = 0
    lines, line, lw = [], "", 0
    for word in re.split(r"( +)", text):
        if not word:
            continue
        ww = swidth(word)
        if lw + ww <= width:
            line, lw = line + word, lw + ww
            continue
        if word.isspace():
            lines.append(line)
            line, lw = " " * indent, indent
            continue
        if lw > indent or (lines == [] and lw > 0):
            lines.append(line)
            line, lw = " " * indent, indent
        while lw + ww > width:
            part, pw = "", 0
            for c in word:
                if lw + pw + cwidth(c) > width:
                    break
                part, pw = part + c, pw + cwidth(c)
            if not part:
                part, pw = word[0], cwidth(word[0])
            lines.append(line + part)
            line, lw = " " * indent, indent
            word = word[len(part):]
            ww = swidth(word)
        line, lw = line + word, lw + ww
    lines.append(line)
    return lines


def classify(line):
    if line.startswith("● "):
        return "tool"
    if line.startswith("  ⎿  "):
        return "failed" if line.endswith("(erreur)") else "result"
    if line.startswith("erreur : "):
        return "error"
    return "text"


INDENT = {"user": 2, "user2": 2, "tool": 2, "result": 5, "failed": 5, "error": 2}
WHEEL = 3                   # lignes par cran de molette
WHEEL_UP = curses.BUTTON4_PRESSED
WHEEL_DOWN = getattr(curses, "BUTTON5_PRESSED", 0x200000)   # absent avant Python 3.10
DENIED = re.compile(r"requires? approval|requested permissions|permission to use .* denied", re.I)
FENCE = re.compile(r"^\s*(```|~~~)")
HEADING = re.compile(r"^#{1,6}\s+")
BULLET = re.compile(r"^(\s*)([-*+]|\d{1,3}[.)])\s+")
INLINE = re.compile(r"(`+)(?P<code>.+?)\1(?!`)|\*\*(?P<bold>\S(?:.*?\S)?)\*\*")


def inline(text, base):
    """Markdown en ligne (`code`, **gras**) -> (texte sans marques, un style par caractere)."""
    out, styles, pos = [], [], 0
    for m in INLINE.finditer(text):
        kind = "code" if m.group("code") is not None else "bold"
        for part, st in ((text[pos:m.start()], base), (m.group(kind), kind)):
            out.append(part)
            styles += [st] * len(part)
        pos = m.end()
    out.append(text[pos:])
    styles += [base] * (len(text) - pos)
    return "".join(out), styles


def segments(text, styles):
    """Regroupe les caracteres voisins de meme style -> [(texte, style)]."""
    segs = []
    for c, st in zip(text, styles):
        if segs and segs[-1][1] == st:
            segs[-1][0].append(c)
        else:
            segs.append(([c], st))
    return [("".join(cs), st) for cs, st in segs]


def fit(text, width):
    """Coupe a width colonnes, avec des points de suspension."""
    if swidth(text) <= width:
        return text
    out, used = [], 0
    for c in text:
        used += cwidth(c)
        if used > width - 1:
            break
        out.append(c)
    return "".join(out).rstrip() + "…"


def compact(kind, text, work, width):
    """Appel d'outil ou resultat -> une seule ligne lisible (Ctrl-O : texte complet)."""
    text = clean(text)
    head, body = ("● ", text[2:]) if kind == "tool" else ("  ⎿  ", text[5:])
    if kind == "failed":
        body = body[:-len("(erreur)")].rstrip()
        if DENIED.search(body):
            body = "refuse : non autorise par le runner (--tools, --permission-mode)"
        else:
            body = "erreur : " + body
    body = re.sub(r"</?(persisted-output|tool_use_error)>", " ", body)
    body = re.sub(r"(\(|^)cd %s/?\s*&&\s*" % re.escape(work), r"\1", body)
    body = body.replace(work + "/", "")
    body = re.sub(r"\s+", " ", body).strip() or "(vide)"
    end = ")" if kind == "tool" and body.endswith(")") else ""
    if swidth(head + body) > width:
        body = fit(body, width - swidth(head + end)) + end
    return head + body


def layout_entry(kind, text, width):
    """Une entree de la conversation -> lignes d'ecran, chacune en [(texte, style)]."""
    text = clean(text)
    indent = INDENT.get(kind, 0)
    if kind == "user":
        text, styles = "› " + text, ["user"] * 2 + ["bold"] * len(text)
    elif kind == "user2":
        text = "  " + text
        styles = ["bold"] * len(text)
    elif kind == "tool":
        name = text.find("(")
        name = len(text) if name < 0 else name
        styles = ["dot"] * 2 + ["bold"] * (name - 2) + ["text"] * (len(text) - name)
    elif kind == "heading":
        text, styles = inline(HEADING.sub("", text), "bold")
    elif kind == "text":
        m = BULLET.match(text)
        indent = min(m.end(), 12) if m else 0
        text, styles = inline(text, "text")
    else:
        styles = [kind] * len(text)
    out, pos = [], 0
    for i, line in enumerate(wrap(text, width, indent)):
        pad = min(indent, len(line)) if i else 0
        body = line[pad:]
        # wrap() ne retire que des espaces, aux coupures : on retrouve la suite.
        at = max(pos, text.find(body, pos))
        pos = at + len(body)
        out.append(segments(line[:pad] + body, ["text"] * pad + styles[at:pos]))
    return out


def duration(secs):
    secs = int(secs)
    if secs < 60:
        return "%ds" % secs
    if secs < 3600:
        return "%dm%02ds" % (secs // 60, secs % 60)
    return "%dh%02dm" % (secs // 3600, secs // 60 % 60)


class History:
    """Prompts deja envoyes, par projet, gardes HORS du dossier synchronise."""

    def __init__(self, bus_path):
        name = hashlib.sha256(os.fsencode(os.path.realpath(bus_path))).hexdigest()[:16]
        self.path = os.path.join(STATE_DIR, "tui-history-%s.jsonl" % name)
        self.items = []
        try:
            with open(self.path, encoding="utf-8", errors="replace") as f:
                for line in f:
                    try:
                        v = json.loads(line)
                    except ValueError:
                        continue
                    if isinstance(v, str):
                        self.items.append(clean(v))
        except OSError:
            return
        if len(self.items) > HISTORY_MAX:
            self.items = self.items[-HISTORY_MAX:]
            try:
                Bus.write_atomic(self.path, "".join(json.dumps(v) + "\n" for v in self.items).encode())
                os.chmod(self.path, 0o600)
            except OSError:
                pass

    def add(self, text):
        if self.items and self.items[-1] == text:
            return
        self.items.append(text)
        try:
            os.makedirs(STATE_DIR, mode=0o700, exist_ok=True)
            fd = os.open(self.path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as f:
                f.write(json.dumps(text) + "\n")
        except OSError:
            pass                        # l'historique reste au moins en memoire


COMMANDS = (
    ("/new", "nouvelle session au prochain prompt"),
    ("/resume", "reprendre une session : /resume <session>"),
    ("/session", "afficher la session en cours"),
    ("/details", "outils et resultats complets ou resumes (Ctrl-O)"),
    ("/mouse", "molette active ou non (sans : selection normale du terminal)"),
    ("/clear", "effacer l'ecran (la session continue)"),
    ("/help", "aide"),
    ("/exit", "quitter"),
)

HELP = [
    "Entree : envoyer    Alt-Entree ou Ctrl-J : nouvelle ligne    Tab : completer une commande",
    "Haut/Bas : ligne precedente/suivante de la saisie, puis historique",
    "Ctrl-Gauche/Droite : mot a mot    Ctrl-W, Ctrl-U, Ctrl-K : effacer mot, avant, apres",
    "Echap ou Ctrl-C pendant une reponse : interrompre l'agent (Ctrl-C encore : ne plus attendre)",
    "Molette, PgPrec/PgSuiv : defiler    Debut/Fin (saisie vide) : haut, bas de la conversation",
    "Ctrl-O : details des outils    Maj + souris : selectionner du texte (Option sous iTerm2)",
    "Ctrl-L : redessiner    Ctrl-C deux fois ou Ctrl-D : quitter",
    "Un prompt envoye pendant une reponse est mis en file ; Haut (saisie vide) le reprend.",
] + ["%-10s %s" % c for c in COMMANDS]


# --- Application ------------------------------------------------------------------------

class App:
    def __init__(self, scr, bus, session, timeout, bell=True):
        self.scr, self.bus, self.session, self.timeout = scr, bus, session, timeout
        self.bell = bell
        self.work = os.path.dirname(bus.path)
        self.details = False            # False : une ligne par appel d'outil ou resultat
        self.entries = []               # (genre, texte)
        self.wrapped = []               # lignes d'ecran : [(texte, style)]
        self.wrap_w = None
        self.scroll = 0                 # lignes remontees depuis le bas
        self.unseen = 0
        self.buf, self.cur = [], 0
        self.history, self.hist = History(bus.path), None
        self.draft = []                 # saisie mise de cote pendant le parcours de l'historique
        self.fence = False              # dans un bloc de code Markdown
        self.tools, self.last_tool = 0, ""
        self.queue = []
        self.job = None
        self.status, self.status_until = "", 0
        self.quit_armed = 0
        self.paste = None
        self.running = True
        self.last_poll = 0
        self.view_h = 10

        curses.raw()
        curses.noecho()
        curses.nonl()
        scr.keypad(True)
        scr.timeout(100)
        if hasattr(curses, "set_escdelay"):
            curses.set_escdelay(25)
        curses.start_color()
        try:
            curses.use_default_colors()
            bg = -1
        except curses.error:
            bg = curses.COLOR_BLACK
        for i, fg in enumerate((curses.COLOR_CYAN, curses.COLOR_GREEN, curses.COLOR_RED,
                                curses.COLOR_YELLOW, curses.COLOR_MAGENTA), start=1):
            curses.init_pair(i, fg, bg)
        self.C = {
            "user": curses.color_pair(1) | curses.A_BOLD,
            "dot": curses.color_pair(2) | curses.A_BOLD,
            "bold": curses.A_BOLD,
            "code": curses.color_pair(1),
            "result": curses.A_DIM,
            "error": curses.color_pair(3),
            "failed": curses.color_pair(3),
            "info": curses.color_pair(4),
            "dim": curses.A_DIM,
            "text": curses.A_NORMAL,
            "head": curses.A_REVERSE,
            "accent": curses.color_pair(5) | curses.A_BOLD,
        }
        curses.mouseinterval(0)
        self.set_mouse(True)
        self._term("\x1b[?2004h")       # collage encadre : un collage multi-ligne n'envoie rien

        self.add("info", "agent-bus : %s" % os.path.dirname(bus.path))
        self.add("dim", "session %s" % (session if session else "nouvelle (creee au premier prompt)"))
        self.add("dim", "/help pour l'aide - Echap interrompt l'agent - Ctrl-C deux fois pour quitter")
        self.add("blank", "")

    @staticmethod
    def _term(seq):
        try:
            sys.stdout.write(seq)
            sys.stdout.flush()
        except OSError:
            pass

    def set_mouse(self, on):
        self.mouse = on
        curses.mousemask(WHEEL_UP | WHEEL_DOWN if on else 0)

    def wheel(self, up):
        self.scroll = max(0, self.scroll + (WHEEL if up else -WHEEL))

    # -- transcription
    def layout(self, kind, text, w):
        if kind in ("tool", "result", "failed") and not self.details:
            text = compact(kind, text, self.work, w - 1)
        return layout_entry(kind, text, w - 1)

    def toggle_details(self):
        self.details = not self.details
        self.wrap_w = None              # remise en page au prochain dessin
        self.flash("outils et resultats : %s" % ("complets" if self.details else "resumes"))

    def add(self, kind, text):
        if kind == "text":
            if FENCE.match(text):
                self.fence = not self.fence
                kind = "dim"
            elif self.fence:
                kind = "code"
            elif HEADING.match(text):
                kind = "heading"
        elif kind != "blank":
            self.fence = False          # le texte de l'agent est fini : bloc jamais referme
        self.entries.append((kind, text))
        if self.wrap_w is not None:
            new = self.layout(kind, text, self.wrap_w)
            self.wrapped.extend(new)
            if self.scroll:
                self.scroll += len(new)
                self.unseen += len(new)

    def rewrap(self, w):
        self.wrap_w = w
        self.wrapped = []
        for kind, text in self.entries:
            self.wrapped.extend(self.layout(kind, text, w))

    def flash(self, msg, secs=3):
        self.status, self.status_until = msg, time.time() + secs

    # -- envoi
    def submit(self):
        text = "".join(self.buf)
        if not text.strip():
            return
        self.buf, self.cur, self.hist = [], 0, None
        self.history.add(text)
        cmd = text.strip()
        if cmd.startswith("/"):
            name, _, arg = cmd.partition(" ")
            if name in ("/exit", "/quit"):
                self.quit()
                return
            if name == "/help":
                for h in HELP:
                    self.add("info", h)
                self.add("blank", "")
                return
            if name == "/new":
                self.session = ""
                self.add("info", "nouvelle session au prochain prompt")
                return
            if name == "/session":
                self.add("info", "session : %s" % (self.session or "nouvelle"))
                return
            if name == "/resume":
                arg = arg.strip()
                if not UUID.match(arg):
                    self.add("error", "session invalide : %s" % arg)
                else:
                    self.session = arg
                    self.add("info", "session reprise : %s" % arg)
                return
            if name == "/details":
                return self.toggle_details()
            if name == "/mouse":
                self.set_mouse(not self.mouse)
                return self.flash("molette " + ("active (Maj + souris : selectionner)" if self.mouse
                                                else "coupee : selection normale du terminal"))
            if name == "/clear":
                self.entries, self.wrapped, self.scroll, self.unseen = [], [], 0, 0
                return
        self.scroll = self.unseen = 0
        if self.job:
            self.queue.append(text)
            self.flash("en file : %d prompt(s) partiront ensuite" % len(self.queue))
        else:
            self.start(text)

    def start(self, text):
        for i, l in enumerate(text.split("\n")):
            self.add("user" if i == 0 else "user2", l)
        self.add("blank", "")
        try:
            mid = self.bus.send(text + "\n", self.session)
        except OSError as e:
            self.add("error", "depot impossible : %s" % e)
            if not self.buf:                # rien n'est perdu : le prompt revient dans la saisie
                self.set_input(text)
            return
        self.tools, self.last_tool = 0, ""
        self.job = Job(self.bus, mid)

    def interrupt(self, hard=False):
        j = self.job
        if not j:
            return
        if j.cancelled and hard:
            self.add("error", "attente abandonnee (l'agent tourne peut-etre encore sur l'autre poste)")
            self.add("blank", "")
            self.job = None
            return
        if not j.cancelled:
            try:
                self.bus.cancel(j.id)
            except OSError as e:
                self.add("error", "interruption impossible : %s" % e)
                return
            j.cancelled = True
            self.flash("interruption demandee a l'autre poste (Ctrl-C encore : ne plus attendre)", 6)

    def quit(self):
        if self.job and not self.job.cancelled:
            try:
                self.bus.cancel(self.job.id)
            except OSError:
                pass
        self.running = False

    # -- suivi du prompt en cours
    def tick(self):
        now = time.time()
        if self.job and now - self.last_poll >= POLL:
            self.last_poll = now
            try:
                events = self.job.poll()
            except OSError as e:
                events = []
                self.flash("lecture du bus : %s" % e)
            for e in events:
                self.on_event(e)
            j = self.job
            if j and self.timeout and now - j.started > self.timeout:
                self.add("error", "pas de reponse apres %ds" % self.timeout)
                self.add("blank", "")
                self.job = None
        if not self.job and self.queue:
            self.start(self.queue.pop(0))

    def on_event(self, e):
        j = self.job
        if e[0] == "line":
            kind = classify(e[1])
            if kind == "tool":
                self.tools += 1
                self.last_tool = clean(e[1][2:])
            if kind == "text" and e[1].strip() and self.entries and \
                    self.entries[-1][0] in ("tool", "result", "failed"):
                self.add("blank", "")       # le texte de l'agent se detache des outils
            self.add(kind, e[1])
        elif e[0] == "stream_bad":
            self.add("error", "FLUX REJETE (signature invalide) : direct arrete, reponse finale verifiee a suivre")
        elif e[0] == "rejected":
            self.add("error", "prompt refuse par l'autre poste : %s" % e[1])
            self.add("blank", "")
            self.bus.clean(j.id)
            self.job = None
        elif e[0] == "result":
            _, err, hdr, content = e
            if err:
                self.add("error", "REPONSE REJETEE (%s) : elle n'a pas ete produite par l'autre poste" % err)
            else:
                if j.shown == 0 or j.stream_bad:
                    for l in content.decode("utf-8", "replace").rstrip("\n").split("\n"):
                        self.add("text", l)
                s = hdr.get("session", "")
                if UUID.match(s):
                    self.session = s
                    try:
                        os.makedirs(CONF_DIR, exist_ok=True)
                        Bus.write_atomic(os.path.join(CONF_DIR, "last-session"), (s + "\n").encode())
                    except OSError:
                        pass
                code = hdr.get("exit", "")
                took = duration(time.time() - j.started)
                if self.tools:
                    took += " · %d outil%s" % (self.tools, "s" if self.tools > 1 else "")
                if code == "0":
                    self.add("dim", "✓ " + took)
                elif code == "143" and j.cancelled:
                    self.add("info", "⏹ interrompu (%s)" % took)
                else:
                    self.add("error", "code %s (%s)" % (code or "?", took))
            self.add("blank", "")
            self.bus.clean(j.id)
            self.job = None
            if self.bell and not j.cancelled and time.time() - j.started >= BELL_AFTER:
                curses.beep()

    # -- saisie
    def set_input(self, text):
        self.buf = list(text)
        self.cur = len(self.buf)

    def word_left(self):
        i = self.cur
        while i > 0 and self.buf[i - 1] in " \n":
            i -= 1
        while i > 0 and self.buf[i - 1] not in " \n":
            i -= 1
        return i

    def word_right(self):
        i, n = self.cur, len(self.buf)
        while i < n and self.buf[i] in " \n":
            i += 1
        while i < n and self.buf[i] not in " \n":
            i += 1
        return i

    def delete_word(self):
        i = self.word_left()
        del self.buf[i:self.cur]
        self.cur = i

    def matches(self):
        """Commandes qui commencent comme la saisie."""
        text = "".join(self.buf)
        if not text.startswith("/") or " " in text or "\n" in text:
            return []
        return [c for c in COMMANDS if c[0].startswith(text)]

    def complete(self):
        m = self.matches()
        if m:
            text = os.path.commonprefix([c[0] for c in m])
            self.set_input(text + " " if m[0][0] == "/resume" and len(m) == 1 else text)

    def vertical(self, step):
        """Haut / Bas : dans la saisie d'abord, puis la file, puis l'historique."""
        rows, pos = self.layout_input(self.scr.getmaxyx()[1] - 3)
        y, x = pos[self.cur]
        if 0 <= y + step < len(rows):
            self.cur = min((i for i, p in enumerate(pos) if p[0] == y + step),
                           key=lambda i: abs(pos[i][1] - x))
            return
        items = self.history.items
        if self.hist is not None and (self.hist >= len(items) or self.buf != list(items[self.hist])):
            self.hist = None                # rappel modifie : c'est une nouvelle saisie
        if step < 0:
            if not self.buf and self.queue:
                self.set_input(self.queue.pop())
                self.flash("prompt retire de la file")
                return
            if self.hist == 0 or not items:
                return
            if self.hist is None:
                self.draft, self.hist = self.buf, len(items)
            self.hist -= 1
        else:
            if self.hist is None:
                return
            self.hist += 1
            if self.hist >= len(items):
                self.hist = None
                self.set_input(self.draft)
                return
        self.set_input(items[self.hist])

    def insert(self, s):
        self.buf[self.cur:self.cur] = list(s)
        self.cur += len(s)
        self.hist = None

    def key(self, ch):
        if self.paste is not None:
            return self.paste_key(ch)
        if isinstance(ch, int):
            return self.special(ch)
        if ch == "\x1b":
            return self.escape()
        if ch == "\r":
            return self.submit()
        if ch == "\n":
            return self.insert("\n")
        if ch == "\x03":                                    # Ctrl-C
            if self.job:
                return self.interrupt(hard=True)
            if self.buf:
                self.buf, self.cur = [], 0
                return
            if time.time() - self.quit_armed < 2:
                return self.quit()
            self.quit_armed = time.time()
            return self.flash("Ctrl-C encore pour quitter", 2)
        if ch == "\x04":                                    # Ctrl-D
            if not self.buf:
                return self.quit()
            if self.cur < len(self.buf):
                del self.buf[self.cur]
            return
        if ch in ("\x7f", "\x08"):
            return self.special(curses.KEY_BACKSPACE)
        if ch == "\x01":
            return self.special(curses.KEY_HOME)
        if ch == "\x05":
            return self.special(curses.KEY_END)
        if ch == "\x15":                                    # Ctrl-U
            del self.buf[:self.cur]
            self.cur = 0
            return
        if ch == "\x0b":                                    # Ctrl-K
            del self.buf[self.cur:]
            return
        if ch == "\x17":                                    # Ctrl-W
            return self.delete_word()
        if ch == "\x0f":                                    # Ctrl-O
            return self.toggle_details()
        if ch == "\x0c":                                    # Ctrl-L
            self.scr.clearok(True)
            return
        if ch == "\t":
            if self.buf and self.buf[0] == "/":
                return self.complete()
            return self.insert("    ")
        if ch >= " ":
            return self.insert(ch)

    def escape(self):
        """Echap seul, Alt-<touche> ou sequence du terminal (lue en entier)."""
        self.scr.timeout(25)
        seq = ""
        try:
            while len(seq) < 16:
                try:
                    c = self.scr.get_wch()
                except curses.error:
                    break
                if isinstance(c, int):      # Alt-<touche speciale> : surtout pas un Echap
                    if c == curses.KEY_BACKSPACE:
                        self.delete_word()
                    return
                seq += c
                if seq[0] == "[":
                    if len(seq) > 1 and "@" <= c <= "~":
                        break
                elif seq[0] != "O" or len(seq) == 2:
                    break
        finally:
            self.scr.timeout(100)
        if seq in ("\r", "\n"):                             # Alt-Entree
            self.insert("\n")
        elif seq == "[200~":                                # debut de collage
            self.paste = ""
        elif seq in ("b", "[1;5D", "[1;3D"):
            self.cur = self.word_left()
        elif seq in ("f", "[1;5C", "[1;3C"):
            self.cur = self.word_right()
        elif seq in ("\x7f", "\x08"):                       # Alt-Retour arriere
            self.delete_word()
        elif seq == "":                                     # Echap seul
            if self.job:
                self.interrupt()
            else:
                self.buf, self.cur = [], 0
        elif seq.startswith(("[<64;", "[<65;")):            # molette (SGR) inconnue de terminfo
            self.wheel(up=seq[3] == "4")
        # autre sequence : ignoree

    def paste_key(self, ch):
        if isinstance(ch, int):
            return
        self.paste += ch
        if self.paste.endswith("\x1b[201~"):
            text = self.paste[:-6].replace("\r\n", "\n").replace("\r", "\n")
            self.paste = None
            self.insert(clean(text))            # garde les retours a la ligne

    def special(self, k):
        if k == curses.KEY_RESIZE:
            curses.update_lines_cols()
            self.wrap_w = None
        elif k == curses.KEY_MOUSE:
            try:
                b = curses.getmouse()[4]
            except curses.error:
                return
            if b & (WHEEL_UP | WHEEL_DOWN):
                self.wheel(up=bool(b & WHEEL_UP))
        elif k == curses.KEY_BACKSPACE:
            if self.cur > 0:
                del self.buf[self.cur - 1]
                self.cur -= 1
        elif k == curses.KEY_DC:
            if self.cur < len(self.buf):
                del self.buf[self.cur]
        elif k == curses.KEY_LEFT:
            self.cur = max(0, self.cur - 1)
        elif k == curses.KEY_RIGHT:
            self.cur = min(len(self.buf), self.cur + 1)
        elif k in (curses.KEY_HOME, curses.KEY_END) and not self.buf:
            self.scroll = len(self.wrapped) if k == curses.KEY_HOME else 0
        elif k == curses.KEY_HOME:
            while self.cur > 0 and self.buf[self.cur - 1] != "\n":
                self.cur -= 1
        elif k == curses.KEY_END:
            while self.cur < len(self.buf) and self.buf[self.cur] != "\n":
                self.cur += 1
        elif k in (curses.KEY_UP, curses.KEY_DOWN):
            self.vertical(-1 if k == curses.KEY_UP else 1)
        elif k in (curses.KEY_PPAGE, curses.KEY_NPAGE):
            page = max(1, self.view_h - 2)
            if k == curses.KEY_PPAGE:
                self.scroll += page
            else:
                self.scroll = max(0, self.scroll - page)
        elif k == curses.KEY_ENTER:
            self.submit()
        else:
            name = curses.keyname(k)
            if name in (b"kLFT5", b"kLFT3"):
                self.cur = self.word_left()
            elif name in (b"kRIT5", b"kRIT3"):
                self.cur = self.word_right()

    # -- dessin
    def put(self, y, x, s, attr=0):
        h, w = self.scr.getmaxyx()
        if y < 0 or y >= h or x >= w:
            return
        room = w - x - (1 if y == h - 1 else 0)
        out, used = "", 0
        for c in s:
            cw = cwidth(c)
            if used + cw > room:
                break
            out, used = out + c, used + cw
        try:
            self.scr.addstr(y, x, out, attr)
        except curses.error:
            pass

    def layout_input(self, width):
        """-> (lignes d'ecran, position (ligne, colonne) de chaque place du curseur)."""
        lines, pos, lw = [[]], [], 0
        for c in self.buf:
            cw = 0 if c == "\n" else cwidth(c)
            if lw + cw > width:
                lines.append([])
                lw = 0
            pos.append((len(lines) - 1, lw))
            if c == "\n":
                lines.append([])
                lw = 0
            else:
                lines[-1].append(c)
                lw += cw
        pos.append((len(lines) - 1, lw))
        return ["".join(l) for l in lines], pos

    def state_text(self):
        j = self.job
        if not j:
            return "pret"
        secs = time.time() - j.started
        el = duration(secs)
        sp = SPIN[int(time.time() * 10) % len(SPIN)]
        if j.cancelled:
            return "%s interruption demandee... %s" % (sp, el)
        if j.state == "sent":
            hint = " - aucun runner ? dossier synchronise ?" if secs >= 15 else ""
            return "%s envoye, en attente de l'autre poste %s%s" % (sp, el, hint)
        tool = self.last_tool and compact("tool", "● " + self.last_tool, self.work, 50)[2:]
        return "%s en cours %s%s" % (sp, el, " · " + tool if tool else "")

    def panel(self, room):
        """Lignes entre la conversation et la saisie : commandes possibles, sinon file."""
        if room < 1:
            return []
        m = self.matches()
        if m:
            return [("%-10s %s" % c, "info") for c in m[:room]]
        out = [("⋯ en file : " + q.replace("\n", " ⏎ "), "dim") for q in self.queue]
        if len(out) > min(room, 3):
            keep = min(room, 3) - 1
            out = out[:keep] + [("⋯ et %d autre(s) en file" % (len(out) - keep), "dim")]
        return out

    def draw(self):
        scr = self.scr
        h, w = scr.getmaxyx()
        scr.erase()
        if h < 8 or w < 30:
            self.put(0, 0, "terminal trop petit")
            scr.refresh()
            return
        if self.wrap_w != w:
            self.rewrap(w)
        lines, pos = self.layout_input(w - 3)
        cy, cx = pos[self.cur]
        ih = min(len(lines), 8, h - 6)
        top = max(0, cy - ih + 1)
        panel = self.panel(min(len(COMMANDS), h - ih - 6))
        self.view_h = vh = h - ih - 3 - len(panel)

        # en-tete
        sess = self.session[:8] if self.session else "nouvelle"
        proj = os.path.dirname(self.bus.path).replace(os.path.expanduser("~"), "~", 1)
        head = " agent-bus  %s  session %s " % (proj, sess)
        self.put(0, 0, head.ljust(w), self.C["head"])

        # transcription
        total = len(self.wrapped)
        self.scroll = min(self.scroll, max(0, total - vh))
        start = max(0, total - vh - self.scroll)
        for row, segs in enumerate(self.wrapped[start:start + vh]):
            x = 0
            for text, style in segs:
                self.put(1 + row, x, text, self.C.get(style, 0))
                x += swidth(text)
        for i, (text, style) in enumerate(panel):
            self.put(1 + vh + i, 2, text, self.C[style])

        # separateur et etat
        sep_y = h - ih - 2
        msg = self.status if time.time() < self.status_until else self.state_text()
        if not self.scroll:
            self.unseen = 0
        elif self.unseen:
            msg = "↓ %d nouvelle(s) ligne(s) · %s" % (self.unseen, msg)
        else:
            msg = "↓ %d ligne(s) plus bas · %s" % (self.scroll, msg)
        self.put(sep_y, 0, "─" * w, self.C["dim"])
        self.put(sep_y, 1, " %s " % msg, self.C["accent"] if self.job else self.C["dim"])

        # saisie
        for i, l in enumerate(lines[top:top + ih]):
            self.put(sep_y + 1 + i, 0, "›" if i + top == 0 else " ", self.C["user"])
            self.put(sep_y + 1 + i, 2, l)
        if self.scroll:
            foot = "Molette, PgPrec/PgSuiv defiler · Fin (saisie vide) revenir en bas"
        elif self.job:
            foot = "Echap interrompre · Entree mettre en file · Ctrl-O details · molette defiler"
        else:
            foot = "Entree envoyer · Alt-Entree ligne · Haut historique · / commandes · /help"
        self.put(h - 1, 0, foot, self.C["dim"])
        try:
            curses.curs_set(1)
            scr.move(sep_y + 1 + cy - top, 2 + cx)
        except curses.error:
            pass
        scr.refresh()

    def run(self):
        try:
            while self.running:
                self.tick()
                self.draw()
                try:
                    ch = self.scr.get_wch()
                except curses.error:
                    continue
                except KeyboardInterrupt:
                    ch = "\x03"
                self.key(ch)
                # Tout ce qui est deja arrive (collage) avant de redessiner.
                for _ in range(20000):
                    if not self.running:
                        break
                    self.scr.timeout(0)
                    try:
                        ch = self.scr.get_wch()
                    except curses.error:
                        break
                    self.key(ch)
                self.scr.timeout(100)
        finally:
            self._term("\x1b[?2004l")


def main():
    ap = argparse.ArgumentParser(description="Terminal plein ecran pour agent-bus (poste A).")
    ap.add_argument("--work", default="", help="dossier du projet (defaut : recherche de .agent-bus "
                                               "en remontant depuis le dossier courant)")
    ap.add_argument("--key", default=os.path.join(CONF_DIR, "key"), help="fichier cle")
    ap.add_argument("-c", "--continue", dest="cont", action="store_true", help="reprend la derniere session")
    ap.add_argument("--resume", default="", help="reprend une session donnee")
    ap.add_argument("--timeout", type=int, default=0, help="abandonne l'attente apres S secondes")
    ap.add_argument("--no-bell", action="store_true",
                    help="pas de signal sonore a la fin d'une reponse longue")
    a = ap.parse_args()
    try:
        work, path = open_bus(a.work)
        bus = Bus(path, load_key(a.key, path))
        si = os.path.join(work, ".cotransfert", ".syncignore")
        if os.path.isfile(si):
            with open(si, errors="replace") as f:
                if "abtmp" not in f.read():
                    print("agent-bus-tui: attention : ajouter la ligne *.abtmp a %s" % si, file=sys.stderr)
                    time.sleep(2)
        session = a.resume
        if a.cont:
            try:
                with open(os.path.join(CONF_DIR, "last-session")) as f:
                    session = f.read().strip()
            except OSError:
                raise BusError("aucune session precedente")
        if session and not UUID.match(session):
            raise BusError("session invalide : %s" % session)
        if not sys.stdin.isatty() or not sys.stdout.isatty():
            raise BusError("terminal requis (pour un script : agent-bus.sh ask)")
    except BusError as e:
        print("agent-bus-tui: %s" % e, file=sys.stderr)
        return 2
    locale.setlocale(locale.LC_ALL, "")
    os.environ.setdefault("ESCDELAY", "25")
    last = []

    def ui(scr):
        app = App(scr, bus, session, a.timeout, not a.no_bell)
        try:
            app.run()
        finally:
            last.append(app.session)

    curses.wrapper(ui)
    if last and last[0]:
        print("session %s (la reprendre : --resume %s)" % (last[0], last[0]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
