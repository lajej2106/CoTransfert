# cotransfert-hub : le hub de CoTransfert en Rust, un relais entre deux clients

Le hub **ne garde aucun fichier** : il relie deux clients Java et transmet a l'un
ce que l'autre envoie, dans l'ordre, au fil de l'eau. Manifestes, contenus et
suppressions ne font que passer par sa memoire. Pas de dossier synchronise, pas
d'index, pas de copie de conflit, pas de surveillance de disque sur le hub.

Les **clients restent l'agent Java** (`cotransfert.jar`), avec le meme protocole
de cadres et le meme chiffrement (X25519 + AES-256-GCM, PBKDF2) : chacun croit
parler a un hub ordinaire. Ce binaire vise un poste qui peut accepter une
connexion entrante (Linux, Windows ou macOS ; aucune installation, aucun droit
administrateur).

## Relier deux clients

Un nom de dossier **par client**, avec la **meme valeur** sur le hub. Cette valeur
n'est qu'une etiquette : elle n'est jamais ouverte (un ancien fichier qui y met un
chemin convient tel quel).

```text
# hub                                        # client 1
root.MonProjet=MonProjet                     root.MonProjet=C:\work\MonProjet
root.MonProjet-poste2=MonProjet
                                             # client 2
                                             root.MonProjet-poste2=C:\work\MonProjet
```

- **Les deux clients doivent etre connectes en meme temps.** Un client seul attend ;
  ce qu'il a change entre-temps part quand l'autre arrive. Si l'un part, l'autre
  se remet en attente ; au retour, les deux dossiers sont compares de nouveau. Un
  client qui disparait sans fermer sa connexion (veille, reseau) est ecarte apres
  60 s de silence.
- **Deux clients par dossier, pas plus** : l'index d'un client ne decrit qu'un seul
  autre poste. Plusieurs paires sont possibles, avec des valeurs differentes.
- **Un nom par poste, jamais partage** : deux postes sous le meme nom se coupent
  mutuellement la session (le journal du hub le signale).
- **Conflits** : ils ne concernent que les deux clients et se reglent sur la page
  du poste qui garde la copie. Le hub designe le premier nom de sa configuration
  comme maitre (il ne sert qu'a l'arbitrage).
- **Clients anciens** : ils fonctionnent sans mise a jour, mais commencent a envoyer
  avant l'arrivee de l'autre ; s'ils s'arretent pendant l'attente, une suppression
  faite hors ligne peut etre oubliee et le fichier revenir. Un client a jour attend
  le cadre « pret » du hub avant de parcourir son dossier.
- **Canal `direct` seulement** : cable USB-C / Thunderbolt, ou tout lien ou le client
  joint le hub en TCP (port 47777, decouverte UDP 47778). En clair seulement sur le
  lien direct ou la boucle locale ; ailleurs, `secret=` obligatoire. Le hub
  dechiffre puis rechiffre : c'est une machine de confiance. Les canaux par lots
  (`drime`, `disque`...) se passent de hub : deux agents Java suffisent.

### Remplacer un hub qui gardait les fichiers

Attendre que les deux clients soient a jour avec l'ancien hub, puis le remplacer,
avec la meme configuration (`channel=direct`). Les index des clients restent
valables. L'ancien dossier du hub n'est plus lu ni modifie : le supprimer a la main
quand il ne sert plus.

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
e2e/e2e.sh tout                # deux vrais clients Java relies par le hub, et clavier-souris
```

Si un vrai hub tourne deja sur ce poste (port 47777) : `export PORT=47877` avant
les deux scripts `e2e/`. Aucun service reel n'est appele.

Dependances : bibliotheques Rust repandues et auditees, uniquement la ou la
bibliotheque standard ne suffit pas (crypto, options de socket, interfaces reseau).

## Lancer

```bash
cotransfert-hub --config ~/cotransfert/cotransfert.conf      # cas normal
cotransfert-hub --new-secret                                  # genere un secret partage
```

- Configuration : `cotransfert.conf` (meme format que l'agent Java, voir
  `packaging/cotransfert.conf.exemple`), par defaut a cote du binaire.
- Journal : `cotransfert-hub.log` a cote de la configuration (tournant, 5 Mio).
- Le processus se surveille lui-meme : il relance son travailleur apres un
  incident. Sous Linux, un service
  **utilisateur** systemd est fourni (`packaging/cotransfert-hub.service`).

### En conteneur

`docker build -t cotransfert-hub rust-hub` construit une image du hub seul
(binaire statique, sans root) ; volume, ports et droits sont decrits en tete de
`rust-hub/Dockerfile`.

## API locale (boucle locale seulement)

`GET /api/status` (`self.roots` : lien de chaque client, dernier etat annonce,
quantites transmises), `GET /api/log`, `GET /api/config`, `POST /api/quit`
(exige `Content-Type: application/json` et `X-CoTransfert: 1`). Port 47790
(`--web-port`). `GET /api/conflicts` est toujours vide : voir les clients.

Ouvertes au lien direct : `/api/status` (lecture seule, pair en lien local) et,
avec un secret, `/maj/liste` et `/maj/fichier` : le client y publie (PUT) puis y lit
la mise a jour scellee du `cotransfert.jar`. Ces deux fichiers, a cote de la
configuration, sont le seul contenu que le hub garde.
