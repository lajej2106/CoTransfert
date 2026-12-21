# cotransfert-hub : le cote hub de CoTransfert, en Rust

Portage **du seul cote hub** de CoTransfert. Il est **compatible avec les
clients Java existants** sur tous les plans du fil : meme protocole de cadres,
memes manifestes et empreintes (CRC-32C), memes lots et acquittements sur les
canaux par lots, meme chiffrement (X25519 + AES-256-GCM, PBKDF2), memes fichiers
de travail (`.cotransfert/index.tsv`, `resolutions.tsv`, `conflicts.log`,
spool `mailbox/`). Un hub Java peut etre remplace par ce hub sur les memes
dossiers sans resynchronisation.

Le **client reste l'agent Java** (`cotransfert.jar`) : c'est lui qui tourne sur
les postes verrouilles (aucun executable natif, voir `CLAUDE.md`). Ce binaire
vise le poste **hub**, qui peut accepter une connexion entrante (Linux, Windows
ou macOS ; aucune installation, aucun droit administrateur).

## Canaux

Un seul canal a la fois, le meme que sur le client (`channel=`) :

| Canal    | Support | Notes |
|----------|---------|-------|
| `direct` | Cable USB-C / Thunderbolt (lien APIPA 169.254/16), ou tout lien ou le client joint le hub en TCP (port 47777) | Decouverte automatique (beacon UDP 47778). En clair seulement sur le lien direct ou la boucle locale ; ailleurs, `secret=` obligatoire. |
| `drime`  | Stockage en ligne Drime, par son API REST | `drime.token=` et `secret=` obligatoires (tout est chiffre). HTTPS sortant uniquement. |
| `disque` | Dossier relais (partage, support amovible) | `relay=` ; utile aussi pour les essais. |

Changer de canal ne perd rien : les lots non acquittes restent dans le spool et
sont redeposes dans le nouveau canal ; ils ne sont abandonnes qu'une fois le
lien direct reconcilie.

## Plusieurs clients sur un meme dossier

Le hub peut relayer un dossier entre plusieurs clients : **un nom de dossier par
client, tous sur le meme chemin du hub**.

```text
# hub                                        # client 1
root.MonProjet=/srv/sync/MonProjet           root.MonProjet=C:\work\MonProjet
root.MonProjet-poste2=/srv/sync/MonProjet
                                             # client 2
                                             root.MonProjet-poste2=C:\work\MonProjet
```

Creations, modifications et suppressions d'un client arrivent sur le hub puis
partent vers les autres ; un client absent rattrape son retard a sa prochaine
session. Cela vaut pour tous les canaux, sans mise a jour des clients. Tous les
clients utilisent le canal (et le secret) du hub.

- **Un nom par poste, jamais partage** : deux postes sous le meme nom se coupent
  mutuellement la session (le journal du hub le signale sur le canal `direct`)
  et melangeraient leurs lots sur `drime` ou `disque`.
- **Conflits** : si deux clients modifient le meme fichier chacun de leur cote, la
  premiere version arrivee reste en place, l'autre est gardee a cote sur le hub ;
  `/api/conflicts` indique par `root` de quel client elle vient. Le choix fait
  sur le hub part vers tous les clients.
- **Sur disque** : le premier client garde `.cotransfert/` (index, spool) comme
  avant ; les autres ont `.cotransfert/clients/<nom>/`. Pour un dossier deja
  synchronise par une version anterieure, laisser le nom existant **en premier**
  lors de l'ajout du deuxieme ; ensuite l'ordre n'a plus d'importance.
- Le **hub Java ne sait pas** partager un chemin entre deux noms.

## Clavier et souris entre deux clients

Le hub peut **relayer** le partage clavier-souris entre deux clients : on pilote
l'un avec le clavier et la souris de l'autre, dans les deux sens, et le texte
copie suit. Le hub lui-meme n'est jamais pilote. Aucune mise a jour des clients :
chacun voit l'autre comme « l'autre poste ».

```text
# hub                      # client 1 (a gauche)      # client 2 (a droite)
channel=direct             channel=direct             channel=direct
secret=...                 secret=... (le meme)       secret=... (le meme)
km.enabled=true            km.enabled=true            km.enabled=true
                           km.edge=droite             km.edge=gauche
```

- Desactive par defaut : a activer sur le hub **et** sur les deux clients. Canal
  `direct` et secret obligatoires.
- **Deux clients a la fois**, les deux premiers relies ; un troisieme attend qu'une
  place se libere. Pour choisir, ne laisser `km.enabled=true` que sur ces deux-la.
- Le hub dechiffre puis rechiffre : frappes et texte copie passent par sa memoire,
  jamais par son journal ni son disque. `km.clipboard=false` sur le hub bloque le texte.
- Etat dans `/api/status` : `self.km.relay` (`clients`, `paired`, `driving`).

Details et limites : `SPEC-km.md`.

## Construire et tester

```bash
cargo build --release          # binaire : target/release/cotransfert-hub
cargo test                     # tests unitaires
e2e/build-java.sh              # construit le client Java de reference
e2e/e2e.sh tout                # hub Rust <-> client Java : direct, direct chiffre, deux clients, clavier-souris, disque, drime
```

Si un vrai hub tourne deja sur ce poste (port 47777) : `export PORT=47877` avant
les deux scripts `e2e/`.

Les essais de bout en bout tournent sur une seule machine (Linux ou WSL) contre
le **vrai client Java** ; le canal drime utilise le faux serveur des tests Java
(`FakeDrimeServer`) : aucun service reel n'est appele.

Dependances : bibliotheques Rust repandues et auditees, uniquement la ou la
bibliotheque standard ne suffit pas (crypto `aes-gcm`/`x25519-dalek`/`pbkdf2`,
TLS `ureq`+`rustls`, zlib `miniz_oxide`, surveillance `notify`, JSON `serde_json`).

## Lancer

```bash
cotransfert-hub --config ~/cotransfert/cotransfert.conf      # cas normal
cotransfert-hub /srv/sync/MonProjet --name MonProjet          # mode simple : un dossier, lien direct
cotransfert-hub --new-secret                                  # genere un secret partage
```

- Configuration : `cotransfert.conf` (meme format que l'agent Java, voir
  `packaging/cotransfert.conf.exemple`), par defaut a cote du binaire.
- Journal : `cotransfert-hub.log` a cote de la configuration (tournant, 5 Mio).
- Le processus se surveille lui-meme : il relance son travailleur apres un
  changement de reglage (code 75) ou un incident. Sous Linux, un service
  **utilisateur** systemd est fourni (`packaging/cotransfert-hub.service`).

### Gros dossiers sous Linux (limite inotify)

La surveillance demande un `watch` par sous-dossier **et par client**. Si le
systeme en accorde moins (`cat /proc/sys/fs/inotify/max_user_watches`, souvent
8192 sur un NAS), le journal indique « dossier parcouru regulierement » : le hub
compare alors dates et tailles toutes les 5 s au moins (davantage si le parcours
est long). Rien n'est perdu, les changements passent seulement un peu plus tard.
Pour retrouver l'envoi immediat, l'administrateur de la machine peut relever la
limite : `sysctl fs.inotify.max_user_watches=524288`.

### En conteneur

`docker build -t cotransfert-hub rust-hub` construit une image du hub seul
(binaire statique, sans root) ; volumes, ports et droits sont decrits en tete de
`rust-hub/Dockerfile`.

## API locale (boucle locale seulement)

Memes routes et meme forme que l'agent Java, pour le serveur MCP (`mcp/`) :
`GET /api/status`, `GET /api/conflicts`, `POST /api/conflicts/resolve`,
`GET /api/log`, `GET /api/config`, `POST /api/config` (politique de conflit),
`POST /api/channel`, `POST /api/quit`. Port 47790 (`--web-port`). Les POST
exigent `Content-Type: application/json` et `X-CoTransfert: 1`.

Ouvertes au lien direct : `/api/status` (lecture seule, pair en lien local) et,
avec un secret sur le canal direct, `/maj/liste` et `/maj/fichier` : le client
y publie (PUT) puis y lit la mise a jour scellee du `cotransfert.jar`.

## Ce qui n'est pas porte

- Partage clavier-souris avec le hub lui-meme (le hub relaie, voir plus haut, mais
  ne pilote pas et n'est pas pilote).
- Page web (IHM) : remplacee par la configuration fichier et l'API locale.
- Canal `webdav` (non demande pour le hub).
- Valise (`--export`/`--import`).
- Les copies de conflit sont horodatees en UTC (le Java : heure locale) ; leur
  format est identique.
