# agent-bus : faire executer un agent IA sur l'autre poste

`agent-bus` se sert du dossier du projet, deja synchronise par CoTransfert,
comme d'une boite aux lettres : le bus est **toujours** son sous-dossier
`.agent-bus/` : le poste A depose un prompt, le poste B le fait executer par un
agent (Claude Code par defaut, ou toute commande qui lit un prompt sur son
entree standard) et depose la reponse.

```text
poste A (client)          hub                       poste B (client)
inbox/<id>.md  ───────►  dossier relaye  ───────►  runner : verifie, execute
outbox/<id>.md ◄───────                  ◄───────  reponse signee
```

Il ne demande aucune modification de CoTransfert : n'importe quel canal
(`direct`, `drime`, `webdav`, `disque`) convient. Avec le hub Rust, un meme
dossier peut etre relaye entre deux clients (voir `rust-hub/README.md`,
« Plusieurs clients sur un meme dossier »). Sur le lien direct la reponse
arrive en quelques secondes ; sur un canal par lots, au rythme des lots.

`agent-bus.sh` (Linux, macOS ; requiert `openssl`, et `jq` sur le poste B
pour l'affichage en direct de Claude Code) et `agent-bus.ps1` (Windows
PowerShell 5.1) utilisent le meme format : les deux postes peuvent etre sur des
systemes differents. Le terminal interactif (`chat`), l'affichage en direct et
l'interruption n'existent pour l'instant que dans `agent-bus.sh` ; avec un
runner `agent-bus.ps1`, `ask` et `chat` recoivent la reponse complete a la fin.

## A lire avant de l'utiliser

- **C'est de l'execution a distance.** Le runner fait executer ce qui arrive
  dans `inbox/`. Restreindre les outils de l'agent (`--tools`), le faire tourner
  sous un compte dedie ou dans un conteneur, et lui donner un dossier de travail
  qui ne contient rien d'autre que le projet. `bypassPermissions` est refuse.
- **L'agent travaille a cote du bus.** Avec Claude Code, le runner lui interdit
  de lire ou modifier `.agent-bus/` et de lire le dossier de la cle
  (`--disallowedTools`). Un outil `Bash` large (`--tools Bash`) passerait outre :
  n'autoriser que des commandes precises (`Bash(npm test:*)`).
- **Mode `auto` par defaut.** `--tools` liste ce qui est autorise d'office ; en
  mode `auto`, Claude Code decide seul pour le reste, commandes `Bash`
  comprises, sans rien demander. `--tools` n'est donc plus une limite stricte.
  Pour s'y tenir : `--permission-mode dontAsk` (hors liste : refuse), ou
  `acceptEdits` (l'ancien defaut).
- **Le hub voit tout en clair** : les fichiers synchronises sont sur son disque.
  C'est pour cela que prompts et reponses sont signes avec une cle que **seuls
  A et B** connaissent. Le hub (ou quiconque ecrit dans le dossier) ne peut ni
  faire executer un prompt, ni falsifier une reponse. Il peut encore lire les
  prompts et les reponses, les retarder ou les supprimer : la signature
  authentifie, elle ne chiffre pas. Ne rien mettre dans un prompt que le hub ne
  doit pas lire.
- **Respecter les regles des postes.** Ce n'est pas un moyen de faire tourner
  un agent IA, ou de piloter un poste, la ou la politique de l'organisation
  l'interdit (`CLAUDE.md`, regle 5).

## Mise en place

1. **Le projet** est un dossier deja synchronise par CoTransfert (par exemple
   `~/work/MonProjet` sur un poste, `C:\work\MonProjet` sur l'autre). Le bus
   est toujours `<projet>/.agent-bus/` : le runner le cree au premier
   lancement, avec un `.gitignore` qui le tient hors de git ; il arrive sur
   l'autre poste par la synchronisation. Il n'y a rien a regler.
2. **Exclure les fichiers en cours d'ecriture** : ajouter cette ligne dans
   `<dossier synchronise>/.cotransfert/.syncignore` :

   ```text
   *.abtmp
   ```

   Chaque fichier est ecrit sous `<nom>.abtmp` puis renomme : l'autre poste ne
   recoit jamais un prompt ou une reponse a moitie ecrit.
3. **La cle**, sur un des postes :

   ```sh
   ./agent-bus.sh keygen          # ou : powershell -ExecutionPolicy Bypass -File agent-bus.ps1 keygen
   ```

   Elle s'affiche. La recopier sur l'autre poste avec `keygen --import`
   (`-Import` sous Windows), **par un autre chemin que le dossier synchronise
   ou le hub** (la taper, la coller dans une session deja ouverte, une cle USB).
   Elle est gardee hors du dossier synchronise :
   `~/.config/cotransfert-agent-bus/key` ou
   `%APPDATA%\cotransfert-agent-bus\key`. Le script refuse une cle placee
   dans le dossier bus.

## Utilisation

Poste B (celui qui execute) :

```sh
./agent-bus.sh run --work ~/work/MonProjet \
    --tools "Read,Grep,Glob,Edit,Write,Bash(npm test:*)"
```

```powershell
powershell -ExecutionPolicy Bypass -File agent-bus.ps1 run -Work C:\work\MonProjet
```

Poste A (celui qui demande), en terminal interactif :

```text
$ cd ~/work/MonProjet          # ou un de ses sous-dossiers
$ ./agent-bus.sh chat
> Lance les tests et corrige ce qui echoue
● Bash(npm test)
  ⎿  3 passing, 1 failing ...
● Read(src/parser.js)
● Edit(src/parser.js)
Le test echouait parce que ...
> Ajoute un test pour ce cas
...
```

Chaque etape de l'agent (texte, outil appele, resultat) s'affiche des qu'elle
arrive sur le poste A : quelques secondes sur le lien direct. La session de
l'agent continue d'un prompt a l'autre. Dans `chat` :

- **Entree** envoie ; une ligne finie par `\` continue sur la suivante ;
- **Ctrl-C** pendant une reponse demande a l'autre poste d'**interrompre**
  l'agent (demande signee) ; un deuxieme Ctrl-C cesse d'attendre ;
- `/new` (nouvelle session), `/session` (session en cours), `/exit`.

Les permissions de l'agent ne se demandent pas en cours de route comme dans
Claude Code : ce que l'agent a le droit de faire est fixe au lancement du
runner (`--tools`, `--permission-mode`).

### Terminal plein ecran : `agent-bus-tui.py`

Sur le poste A, le meme usage en plein ecran, facon Claude Code : la
conversation defile en haut, la saisie reste en bas, une ligne d'etat dit ou en
est l'autre poste (envoye, en cours, interruption demandee).

```sh
cd ~/work/MonProjet && agent-bus-tui.py          # ou --work DIR ; -c, --resume, --timeout, --no-bell
```

Python 3.8 ou plus, bibliotheque standard seulement (`curses` : Linux, macOS,
WSL ; pas Windows natif). Le runner du poste B ne change pas.

| Touche | Effet |
|---|---|
| Entree | envoie (pendant une reponse : mis en file, part ensuite) |
| Alt-Entree, Ctrl-J | nouvelle ligne ; un collage multi-ligne reste dans la saisie |
| Echap, Ctrl-C | pendant une reponse : interrompt l'agent ; Ctrl-C encore : ne plus attendre |
| Haut / Bas | ligne precedente / suivante de la saisie, puis historique (la saisie en cours est gardee) ; saisie vide : reprend le dernier prompt en file |
| Molette, PgPrec / PgSuiv | defile la conversation |
| Debut / Fin, saisie vide | haut / bas de la conversation |
| Ctrl-O | outils et resultats : une ligne chacun, ou texte complet |
| Tab | complete une commande `/...` |
| Ctrl-Gauche / Droite, Alt-B / F | mot a mot |
| Ctrl-A, Ctrl-E, Ctrl-U, Ctrl-K, Ctrl-W | debut, fin, effacer avant, apres, mot precedent |
| Ctrl-C deux fois, Ctrl-D | quitter (un prompt en cours est interrompu) |

Commandes : `/new`, `/resume <session>`, `/session`, `/details`, `/mouse`,
`/clear`, `/help`, `/exit`.

La molette demande au terminal de transmettre la souris : pour selectionner du
texte, tenir Maj (Option sous iTerm2), ou couper la molette avec `/mouse`.
L'historique des prompts est garde par projet, en clair, sur le poste A et hors
du dossier synchronise (`~/.local/state/cotransfert-agent-bus/`, lisible du seul
utilisateur). Un signal sonore annonce la fin d'une reponse de plus de 10 s
(`--no-bell` pour le couper).
Memes verifications que `agent-bus.sh` : flux, reponses et demandes
d'interruption signes, caracteres de controle retires avant affichage.

Pour un script, `ask` envoie un seul prompt :

```sh
cd ~/work/MonProjet
agent-bus.sh ask "Lance les tests et corrige ce qui echoue"
agent-bus.sh ask -c "Maintenant, ajoute un test pour ce cas"      # meme session
agent-bus.sh ask --file consigne.md
git diff | agent-bus.sh ask                                       # entree standard
agent-bus.sh ask --work ~/work/MonProjet "..."                    # depuis ailleurs
```

`ask` attend la reponse, l'affiche (en direct si la sortie est un terminal),
puis retire son prompt de `inbox/`. Ctrl-C interrompt l'agent, comme dans `chat`. Une
fois le prompt retire, le runner retire la reponse de `outbox/` : le bus se
vide tout seul. Le code de sortie de `ask` est celui de l'agent.

Ou est le bus : sur le poste B, `<--work>/.agent-bus`. Sur le poste A, `ask`,
`chat` et `agent-bus-tui.py` cherchent `.agent-bus` dans le dossier courant puis
en remontant (comme git cherche `.git`) ; `--work DIR` le donne directement.
L'ancienne option `--bus` est refusee.

### Options

| `ask` | |
|---|---|
| `-c`, `--continue` | reprend la derniere session de l'agent (memorisee par `ask`) |
| `--resume SESSION` | reprend une session donnee |
| `--file F` | prompt lu dans un fichier |
| `--no-wait` | depose le prompt, affiche son id et rend la main |
| `--work DIR` | dossier du projet (defaut : recherche de `.agent-bus` en remontant) |
| `--keep` | laisse le prompt (et donc la reponse) dans le bus |
| `--timeout S` | abandonne l'attente apres S secondes (code 124) |
| `--live`, `--no-live` | force ou coupe l'affichage en direct (par defaut : si la sortie est un terminal) |

`chat` accepte `--work`, `--key`, `-c`, `--resume` et `--timeout`.

| `run` | |
|---|---|
| `--work DIR` | dossier du projet, ou l'agent travaille (obligatoire) ; le bus est `DIR/.agent-bus` |
| `--tools LISTE` | outils autorises pour Claude Code, `--allowedTools` (defaut `Read,Grep,Glob,Edit,Write`, ou `AGENT_BUS_TOOLS`) |
| `--permission-mode M` | mode de permission de Claude Code (defaut `auto` ; `dontAsk` s'en tient a `--tools`) |
| `--agent-cmd CMD` | autre agent : commande lancee par `sh -c` (`cmd /c` sous Windows), prompt sur l'entree standard, variables `AGENT_BUS_ID` et `AGENT_BUS_SESSION` ; sa sortie part en direct, ligne a ligne |
| `--timeout S` | arrete l'agent apres S secondes (defaut 3600, 0 = sans limite) |
| `--max-age S` | refuse les prompts signes il y a plus de S secondes (defaut 86400) |
| `--interval S` | delai entre deux lectures de `inbox/` (defaut 2) |
| `--no-live` | n'ecrit pas de flux en direct (sans `jq`, il est coupe d'office pour Claude Code) |
| `--once` | traite ce qui attend puis s'arrete |

Sous Windows, les memes options s'ecrivent `-Work`, `-Tools`, `-AgentCmd`, etc.

Avec Claude Code, le runner lance `claude -p` dans `--work` : `--session-id`
pour une nouvelle session, `--resume` pour une suite, et
`--output-format stream-json` pour le direct. La reponse finale contient le
dernier texte de l'agent puis sa sortie d'erreur.

### Codes de sortie de `ask`

| code | sens |
|---|---|
| code de l'agent | reponse verifiee |
| 2 | erreur d'usage (option, cle, dossier) |
| 3 | prompt refuse par le runner, ou reponse dont la signature est fausse |
| 124 | `--timeout` atteint |
| 130 | attente abandonnee (deuxieme Ctrl-C) |
| 143 | agent interrompu a la demande (Ctrl-C) |

## Format et garanties

Dossier bus (`<projet>/.agent-bus/`) :

```text
.gitignore            "*" : le bus reste hors de git
inbox/<id>.md         prompt, ecrit par A seulement
inbox/<id>.cancel     demande d'interruption signee, ecrite par A
outbox/<id>.running   B a commence (indicatif, non signe)
outbox/<id>.stream    flux en direct, chaque ligne signee, ecrit par B
outbox/<id>.md        reponse, ecrite par B seulement
outbox/<id>.rejected  motif d'un refus (indicatif, non signe)
```

Chaque fichier n'a qu'un auteur : la gestion des conflits de CoTransfert
(`keep-both`) n'intervient jamais.

Un message (prompt ou reponse) se compose d'une ligne de signature puis du
contenu signe, octet pour octet, en fins de ligne LF :

```text
sig: <HMAC-SHA256 hexadecimal de tout ce qui suit>
cotransfert-agent-bus: 1
kind: prompt            (ou result, cancel)
id: 20260101-120000-1a2b3c4d
ts: 1767268800          (secondes Unix)
session:                (uuid de la session de l'agent, vide = nouvelle)
exit:                   (code de l'agent, reponses seulement)

<contenu>
```

Le flux en direct a une ligne par etape, signee a part :

```text
<HMAC-SHA256 de "stream\n<id>\n<n>\n<texte>"> <n> <texte>
```

Le poste A n'affiche une ligne qu'une fois sa signature verifiee, et dans
l'ordre (`n` = 1, 2, ...) : une ligne ajoutee, retiree ou deplacee par un tiers
arrete l'affichage en direct, et `ask` montre alors la reponse finale verifiee.
Les caracteres de controle (sequences d'echappement comprises) sont retires
avant affichage : la sortie de l'agent ne peut pas piloter le terminal du
poste A. Une demande d'interruption non signee est ignoree.

Ce que verifie le runner avant d'executer :

- la signature (cle partagee) ;
- `kind: prompt` et un `id` signe identique au nom du fichier : un prompt
  signe recopie sous un autre nom est refuse ;
- l'id n'a jamais ete traite sur ce bus : la liste est gardee **hors du
  dossier synchronise** (`~/.local/state/cotransfert-agent-bus/`,
  `%LOCALAPPDATA%\cotransfert-agent-bus\`). Remettre un ancien prompt ne le
  relance pas, meme si sa reponse a ete effacee ;
- l'horodatage : ni plus vieux que `--max-age`, ni plus de 5 minutes dans le
  futur.

Un prompt est marque comme traite **avant** son execution : apres un arret
brutal du runner, il n'est pas relance (au plus une fois). Un seul runner par
bus et par poste (verrou local).

Ce que verifie `ask` : la signature de la reponse, `kind: result` et l'id
attendu. Une reponse d'un autre prompt, ou fabriquee par un tiers, est refusee.

Limites connues :

- Sous Linux et macOS, la cle passe sur la ligne de commande d'`openssl`
  (visible des autres comptes du poste le temps du calcul). Sur un poste
  partage, preferer un compte dedie.
- La signature n'est pas chiffrante (voir plus haut). La longueur d'un prompt
  n'est pas limitee.
