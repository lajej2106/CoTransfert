# agent-bus : faire executer un agent IA sur l'autre poste

`agent-bus` se sert d'un dossier synchronise par CoTransfert comme d'une boite
aux lettres : le poste A depose un prompt, le poste B le fait executer par un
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

`agent-bus.sh` (Linux, macOS ; requiert `openssl`) et `agent-bus.ps1`
(Windows PowerShell 5.1) utilisent le meme format : les deux postes peuvent
etre sur des systemes differents.

## A lire avant de l'utiliser

- **C'est de l'execution a distance.** Le runner fait executer ce qui arrive
  dans `inbox/`. Restreindre les outils de l'agent (`--tools`), le faire tourner
  sous un compte dedie ou dans un conteneur, et lui donner un dossier de travail
  qui ne contient rien d'autre que le projet. `bypassPermissions` est refuse.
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

1. **Un dossier bus** dans un dossier synchronise, par exemple
   `C:\work\AgentBus` (ou un sous-dossier d'un dossier deja synchronise).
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
./agent-bus.sh run --bus ~/sync/AgentBus --work ~/work/MonProjet \
    --tools "Read,Grep,Glob,Edit,Write,Bash(npm test:*)"
```

```powershell
powershell -ExecutionPolicy Bypass -File agent-bus.ps1 run -Bus C:\work\AgentBus -Work C:\work\MonProjet
```

Poste A (celui qui demande) :

```sh
./agent-bus.sh ask --bus ~/sync/AgentBus "Lance les tests et corrige ce qui echoue"
./agent-bus.sh ask --bus ~/sync/AgentBus -c "Maintenant, ajoute un test pour ce cas"   # meme session
./agent-bus.sh ask --bus ~/sync/AgentBus --file consigne.md
git diff | ./agent-bus.sh ask --bus ~/sync/AgentBus                                    # entree standard
```

`ask` attend la reponse, l'affiche, puis retire son prompt de `inbox/`. Une
fois le prompt retire, le runner retire la reponse de `outbox/` : le bus se
vide tout seul. Le code de sortie de `ask` est celui de l'agent.
`AGENT_BUS=DIR` remplace `--bus` sur les deux postes.

### Options

| `ask` | |
|---|---|
| `-c`, `--continue` | reprend la derniere session de l'agent (memorisee par `ask`) |
| `--resume SESSION` | reprend une session donnee |
| `--file F` | prompt lu dans un fichier |
| `--no-wait` | depose le prompt, affiche son id et rend la main |
| `--keep` | laisse le prompt (et donc la reponse) dans le bus |
| `--timeout S` | abandonne l'attente apres S secondes (code 124) |

| `run` | |
|---|---|
| `--work DIR` | dossier ou l'agent travaille (obligatoire) |
| `--tools LISTE` | outils autorises pour Claude Code, `--allowedTools` (defaut `Read,Grep,Glob,Edit,Write`, ou `AGENT_BUS_TOOLS`) |
| `--permission-mode M` | mode de permission de Claude Code (defaut `acceptEdits`) |
| `--agent-cmd CMD` | autre agent : commande lancee par `sh -c` (`cmd /c` sous Windows), prompt sur l'entree standard, variables `AGENT_BUS_ID` et `AGENT_BUS_SESSION` |
| `--timeout S` | arrete l'agent apres S secondes (defaut 3600, 0 = sans limite) |
| `--max-age S` | refuse les prompts signes il y a plus de S secondes (defaut 86400) |
| `--interval S` | delai entre deux lectures de `inbox/` (defaut 2) |
| `--once` | traite ce qui attend puis s'arrete |

Sous Windows, les memes options s'ecrivent `-Work`, `-Tools`, `-AgentCmd`, etc.

Avec Claude Code, le runner lance `claude -p` dans `--work` : `--session-id`
pour une nouvelle session, `--resume` pour une suite. La reponse contient la
sortie standard puis la sortie d'erreur de l'agent.

### Codes de sortie de `ask`

| code | sens |
|---|---|
| code de l'agent | reponse verifiee |
| 2 | erreur d'usage (option, cle, dossier) |
| 3 | prompt refuse par le runner, ou reponse dont la signature est fausse |
| 124 | `--timeout` atteint |

## Format et garanties

Dossier bus :

```text
inbox/<id>.md         prompt, ecrit par A seulement
outbox/<id>.running   B a commence (indicatif, non signe)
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
kind: prompt            (ou result)
id: 20260101-120000-1a2b3c4d
ts: 1767268800          (secondes Unix)
session:                (uuid de la session de l'agent, vide = nouvelle)
exit:                   (code de l'agent, reponses seulement)

<contenu>
```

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
